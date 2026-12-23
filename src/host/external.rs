//! Negotiated operations on IPC v2. Registration outlives a short-lived request.
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::{HostError, ObserveResult, ReviewId, SubmitOptions, SubmitReply};
use crate::{
    control::{HoldSpec, PauseCause, ProposalOrigin, RefusalCode, SessionState, StepRef, Update},
    decimal,
    desktop::{
        CoordinateSpace, NormPoint, ObservationRef, ObservationViewport, Rect, SemanticSnapshot,
        ViewRegion,
    },
    overlay::OverlayShape,
    session_events::SessionEvent,
    surface::{GestureSet, SurfaceKind, frame::FrameFormats},
};

mod canonical;
mod registry;
mod requests;

pub use registry::{ExternalRegistry, ExternalRoute};
pub use requests::{MAX_REQUEST_BYTES, MAX_REQUEST_RECORDS};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClientId(pub uuid::Uuid);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestId(#[serde(with = "decimal")] pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandDestination {
    LocalBrain,
    External(ClientId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalTurnState {
    Working,
    Executing,
    Reviewing(ReviewId),
    Finished,
    Cancelled,
}

/// Coordination only. Grants and approvals stay with Owner.
#[derive(Clone, Debug)]
pub struct ExternalTurn {
    pub id: u64,
    pub client: ClientId,
    pub origin: ProposalOrigin,
    pub state: ExternalTurnState,
    pub last_activity: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceCapabilities {
    pub kind: SurfaceKind,
    #[serde(with = "decimal")]
    pub binding_generation: u64,
    pub gestures: GestureSet,
    /// Zero when Hold and priority Release are unavailable.
    pub max_hold_ms: u16,
    pub frame_formats: FrameFormats,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<ViewRegion>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostOperations {
    pub observe: bool,
    pub semantic_only: bool,
    pub crop: bool,
    pub annotate: bool,
    pub act: bool,
    pub release: bool,
    pub wait: bool,
    pub verify: bool,
    pub get_result: bool,
    pub external_turn: bool,
    pub take_command: bool,
    pub companion: bool,
    pub read_session_events: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    pub instance_id: uuid::Uuid,
    pub surface: SurfaceCapabilities,
    pub operations: HostOperations,
    pub intervention: bool,
    pub confirmation: bool,
    pub preflight: bool,
    pub client_scope: ClientId,
    pub action_admission: bool,
    pub text_entry: bool,
}

impl HostCapabilities {
    /// Negotiate down from the Owner's effective operations and bound surface.
    pub fn for_client(&self, client: ClientId) -> Self {
        let mut caps = self.clone();
        caps.client_scope = client;
        let surface = &mut caps.surface;
        caps.operations.semantic_only &=
            caps.operations.observe && surface.kind == SurfaceKind::Native;
        if surface.kind == SurfaceKind::ExternalCapture {
            surface.gestures = GestureSet::default();
            caps.operations.act = false;
            caps.operations.release = false;
            caps.action_admission = false;
        }
        if surface.kind != SurfaceKind::Native {
            caps.text_entry &= surface.gestures.text;
            surface.gestures.text = caps.text_entry;
        }
        surface.gestures.hold &=
            caps.operations.act && caps.operations.release && surface.max_hold_ms != 0;
        surface.max_hold_ms = if surface.gestures.hold {
            surface.max_hold_ms.min(crate::config::HARD_MAX_HOLD_MS)
        } else {
            0
        };
        caps
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointerHint {
    pub source: ObservationRef,
    pub display_id: String,
    pub bounds: Rect,
    #[serde(with = "decimal")]
    pub topology_revision: u64,
    pub point: NormPoint,
    /// Relative to local receipt, independent of the companion's clock.
    pub ttl_ms: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CompanionSignal {
    RequestStatus,
    Pause,
    Stop,
    SubmitPrompt { text: String },
    VoiceGateHint { open: bool },
    PointerHint(PointerHint),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondaryStatus {
    pub state: SessionState,
    pub pause_cause: Option<PauseCause>,
    #[serde(default, skip_serializing_if = "crate::control::is_false")]
    pub error_pause: bool,
    pub active: bool,
    pub recording: bool,
    pub microphone_active: bool,
    pub pending_review: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalAction {
    Update(Update),
    Hold(HoldSpec),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActRequest {
    pub observation: ObservationRef,
    #[serde(default)]
    pub coordinates: CoordinateSpace,
    pub action: ExternalAction,
    #[serde(default)]
    pub options: SubmitOptions,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnotationRequest {
    pub observation: ObservationRef,
    #[serde(default)]
    pub coordinates: CoordinateSpace,
    pub changes: Vec<OverlayShape>,
}

fn include_image_default() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalRequest {
    ReleaseAll,
    RegisterClient,
    RetireClient {
        client: ClientId,
    },
    BeginTurn {
        client: ClientId,
        request_id: RequestId,
    },
    TakeCommand {
        client: ClientId,
        request_id: RequestId,
    },
    Observe {
        client: ClientId,
        #[serde(default = "include_image_default")]
        include_image: bool,
        monitor_id: Option<String>,
        roi: Option<Rect>,
        max_size: Option<(u32, u32)>,
        #[serde(default, with = "decimal::optional")]
        since_observation_id: Option<u64>,
    },
    Crop {
        client: ClientId,
        source: ObservationRef,
        roi: Rect,
        max_size: Option<(u32, u32)>,
    },
    Annotate {
        client: ClientId,
        request_id: RequestId,
        annotation: AnnotationRequest,
    },
    Act {
        client: ClientId,
        request_id: RequestId,
        action: ActRequest,
    },
    Release {
        client: ClientId,
        request_id: RequestId,
        step: StepRef,
    },
    Wait {
        client: ClientId,
        duration_ms: u32,
    },
    Verify {
        client: ClientId,
        step: StepRef,
    },
    GetResult {
        client: ClientId,
        request_id: RequestId,
    },
    Finish {
        client: ClientId,
        request_id: RequestId,
        #[serde(with = "decimal")]
        turn_id: u64,
    },
    Companion {
        client: ClientId,
        #[serde(with = "decimal")]
        sequence: u64,
        signal: CompanionSignal,
    },
    ReadSessionEvents {
        client: ClientId,
        #[serde(with = "decimal")]
        after: u64,
    },
}

impl ExternalRequest {
    /// Validate before selecting either the local or attached observation path.
    pub fn validate_selectors(&self) -> Result<(), HostError> {
        if let Self::Observe {
            include_image: false,
            monitor_id,
            roi,
            max_size,
            since_observation_id,
            ..
        } = self
            && (monitor_id.is_some()
                || roi.is_some()
                || max_size.is_some()
                || since_observation_id.is_some())
        {
            return Err(HostError::Invalid(
                "image selectors require include_image=true".into(),
            ));
        }
        Ok(())
    }
}

/// Owner compares normalized values within the instance, Session, client and Turn.
/// BeginTurn is reserved before a Turn exists.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalMutation {
    BeginTurn,
    TakeCommand,
    Annotate(AnnotationRequest),
    Act(ActRequest),
    Release(StepRef),
    Finish { turn_id: u64 },
}

pub struct RequestRecord {
    pub request_id: RequestId,
    pub canonical: CanonicalMutation,
    pub state: RequestState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestState {
    Pending,
    InFlight(StepRef),
    Begun(ProposalOrigin),
    Command(Option<String>),
    Submitted(Box<SubmitReply>),
    Completed,
    Refused(RefusalCode),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalReply {
    Registered(HostCapabilities),
    Image {
        result: ObserveResult,
        viewport: ObservationViewport,
    },
    Semantic(SemanticSnapshot),
    Result(RequestState),
    Status(SecondaryStatus),
    Events(Vec<SessionEvent>),
    Acknowledged,
}

pub trait ExternalHost: Send + Sync {
    fn request(&self, request: ExternalRequest) -> BoxFuture<'_, Result<ExternalReply, HostError>>;
}

#[cfg(test)]
mod registry_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_false_selects_semantic_only() {
        let client = ClientId(uuid::Uuid::nil());
        let mut body = serde_json::json!({"observe": {"client": client}});
        for expected in [true, false] {
            let request: ExternalRequest = serde_json::from_value(body.clone()).unwrap();
            assert!(
                matches!(request, ExternalRequest::Observe { include_image, .. } if include_image == expected)
            );
            body["observe"]["include_image"] = false.into();
        }
    }
}
