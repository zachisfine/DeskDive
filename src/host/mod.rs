pub mod external;
pub mod ipc;
pub mod local;
pub mod observation;

pub use external::*;
pub use ipc::IpcHost;
pub use local::LocalHost;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    control::{
        BlockOutcome, ControlError, ControlStatus, Envelope, GrantOwner, ResultMsg,
        SessionResetOutcome, SessionState, Update, blocked,
    },
    desktop::{CaptureRequest, MonitorInfo, PointerState, Rect, WindowInfo},
    models::Verdict,
};

pub const IPC_PROTOCOL_VERSION: u32 = 2;

/// Owner-authorized local read context. Never serialize the monotonic origin
/// or the privacy policy to a client. Recheck the scope after async traversal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationAccess {
    pub session_id: String,
    pub binding: crate::surface::SurfaceBinding,
    pub clock_origin: tokio::time::Instant,
    pub generation_id: u64,
    pub topology_revision: u64,
    pub excluded_apps: Vec<String>,
}

/// Actual delivered pixels for a derived image. The Owner supplies the
/// original observation stamp, surface geometry and source raster.
#[derive(Clone, Copy, Debug)]
pub struct DeliveredView {
    pub view_id: crate::desktop::ViewId,
    pub roi: Rect,
    pub raster: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReviewId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    Busy(GrantOwner),
    Blocked(SessionState),
    Nack {
        reason: String,
        current_generation: u64,
        current_revision: u64,
    },
    Failed(String),
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    pub observation_id: u64,
    pub queued_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grounding_ms: Option<u64>,
    pub execution_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Assessment {
    NotRequested,
    Evidence(Verdict),
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionOutcome {
    Rejected(Rejection),
    Reviewing(ReviewId),
    Planned(Plan),
    Applied {
        receipt: ExecutionReceipt,
        verification: Assessment,
    },
    Block(BlockOutcome),
}

impl SubmissionOutcome {
    pub fn from_result(msg: ResultMsg, pending_review: Option<u64>, state: SessionState) -> Self {
        match msg {
            ResultMsg::Executed { receipt, timings } => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: receipt.observation_id,
                    queued_ms: timings.queued.as_millis() as u64,
                    grounding_ms: timings.grounding.map(|d| d.as_millis() as u64),
                    execution_ms: timings.execution.as_millis() as u64,
                },
                verification: Assessment::NotRequested,
            },
            ResultMsg::Verified(ev) => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: ev.observation_id,
                    queued_ms: 0,
                    grounding_ms: None,
                    execution_ms: ev.elapsed.as_millis() as u64,
                },
                verification: Assessment::Evidence(ev.verdict),
            },
            ResultMsg::AppliedUnverified { receipt, reason } => Self::Applied {
                receipt: ExecutionReceipt {
                    observation_id: receipt.observation_id,
                    queued_ms: 0,
                    grounding_ms: None,
                    execution_ms: receipt
                        .completed_at
                        .saturating_duration_since(receipt.started_at)
                        .as_millis() as u64,
                },
                verification: Assessment::Unavailable(reason),
            },
            ResultMsg::Planned {
                observation_id,
                preview,
            } => Self::Planned(Plan {
                observation_id: Some(observation_id),
                planned_steps: None,
                label: preview.and_then(|p| p.label),
            }),
            ResultMsg::Block(outcome) => Self::Block(outcome),
            ResultMsg::StillExported { .. } => Self::Rejected(Rejection::Invalid(
                crate::control::STILL_EXPORT_UNAVAILABLE.into(),
            )),
            ResultMsg::Failed(reason) => Self::Rejected(Rejection::Failed(reason)),
            ResultMsg::Nack {
                reason,
                current_generation,
                current_revision,
            } => {
                if let Some(id) = pending_review {
                    Self::Reviewing(ReviewId(id))
                } else if blocked(state) {
                    Self::Rejected(Rejection::Blocked(state))
                } else {
                    Self::Rejected(Rejection::Nack {
                        reason,
                        current_generation,
                        current_revision,
                    })
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostAction {
    #[default]
    Automatic,
    ClientManaged,
}

impl SubmitOptions {
    pub(crate) fn validate(
        self,
        owner: Option<GrantOwner>,
        update: &Update,
    ) -> Result<(), HostError> {
        use crate::{control::Action, models::Target};
        if self == Self::default()
            || owner == Some(GrantOwner::Mcp)
                && matches!(
                    update,
                    Update::Ready(
                        Action::Move {
                            target: Target::Point(_)
                        } | Action::Click {
                            target: Target::Point(_),
                            ..
                        } | Action::Scroll {
                            target: Target::Point(_),
                            ..
                        }
                    )
                )
        {
            return Ok(());
        }
        Err(HostError::Invalid(
            "Submission options require an MCP point move, click or scroll".into(),
        ))
    }
}

impl PostAction {
    fn is_automatic(&self) -> bool {
        *self == Self::Automatic
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubmitOptions {
    #[serde(skip_serializing_if = "PostAction::is_automatic")]
    pub post_action: PostAction,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub return_observation: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitReply {
    pub outcome: SubmissionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<HostObservation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostObservation {
    pub observation_id: u64,
    pub bounds: Rect,
    pub image: Vec<u8>,
    #[serde(default)]
    pub monitors: Vec<MonitorInfo>,
    #[serde(default)]
    pub active_window: Option<WindowInfo>,
    #[serde(default)]
    pub pointer: Option<PointerState>,
}

/// Client-held pre-JPEG differential viewport comparison token.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObserveToken {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_id: Option<String>,
    pub bounds: Rect,
    pub topology_hash: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roi: Option<Rect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<PointerState>,
    pub raw_digest: u128,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ObserveResult {
    Full(HostObservation),
    Unchanged {
        #[serde(with = "crate::decimal")]
        observation_id: u64,
        bounds: Rect,
        monitors: Vec<MonitorInfo>,
        active_window: Option<WindowInfo>,
        pointer: Option<PointerState>,
        digest: u128,
    },
}

#[derive(Debug, Error)]
pub enum HostError {
    #[error("Control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("Action blocked by session state ({0:?})")]
    Blocked(SessionState),
    #[error("IPC protocol mismatch: {0}")]
    ProtocolMismatch(String),
    #[error("Invalid request: {0}")]
    Invalid(String),
    #[error("Host unavailable: {0}")]
    Unavailable(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
}

pub trait Host: Send + Sync {
    /// Optional IPC v2 extension. Probe before registration. A missing
    /// extension never authorizes a legacy screenshot for a semantic read.
    fn external(&self) -> Option<&dyn ExternalHost> {
        None
    }

    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>>;
    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>>;
    fn observe_since(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
        _since: Option<ObserveToken>,
    ) -> BoxFuture<'_, Result<ObserveResult, HostError>> {
        Box::pin(async move { self.observe(request, roi).await.map(ObserveResult::Full) })
    }
    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>>;
    fn submit_with_options(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
        options: SubmitOptions,
    ) -> BoxFuture<'_, Result<SubmitReply, HostError>> {
        Box::pin(async move {
            if options != SubmitOptions::default() {
                return Err(HostError::Unavailable(
                    "Submission options unsupported".into(),
                ));
            }
            Ok(SubmitReply {
                outcome: self.submit(owner, envelope, update).await?,
                observation: None,
            })
        })
    }
    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>>;
    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>>;
}
