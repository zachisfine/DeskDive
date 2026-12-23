//! The control owner serializes model, HUD and MCP requests for one session.

use std::{sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    time::Instant,
};

pub mod block;
mod canvas;
pub mod claim;
mod execution;
mod gate;
mod hold;
mod instant;
mod lineage;
mod motion;
mod native;
mod owner;
pub mod policy;
pub mod validation;
mod work;

pub use crate::models::ExchangeRef;
pub use crate::surface::{
    SceneInvalidated, SurfaceBinding, SurfaceBindingRef, SurfaceGesture, SurfaceKind,
};
pub use block::{ActionBlock, ActionBlockStep, BlockOutcome};
pub use canvas::{AnnotationLayer, AnnotationLifecycle, AnnotationOwner};
pub use claim::{ClaimError, DesktopClaim};
pub use gate::Effect;
pub use hold::{
    HeldGroup, HeldInput, HeldInputState, HeldInputs, HeldKeys, HoldSpec, HoldState, Modifier,
};
pub use lineage::*;
pub(crate) use owner::authority::EpochRef;
pub use owner::{
    admission::AdmissionDecision,
    authority::{Authority, ExecutionEpoch, GrantId, GrantLease, GrantOwner, ProposalOrigin},
    review::{ReviewApproval, ReviewOrigin},
    session::ProvisionalOrigin,
};
pub use policy::{PolicyDecision, PolicyReason};
pub use validation::ControlValidation;

use crate::audio::{AudioBackend, AudioError};
use crate::desktop::{
    CaptureRequest, DesktopBackend, DesktopError, MouseButton, NormPoint, Observation, Receipt,
    Rect,
};
use crate::host::{PostAction, SubmitOptions};
use crate::models::{ModelBundle, ModelError, Target, Verdict};
use crate::overlay::{ConfirmPreview, HudTarget, Overlay, OverlayError, OverlayShape};

pub(crate) const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Larger values are more cautious. Combining restrictions uses `max`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    #[default]
    Standard,
    #[serde(alias = "step-confirm")]
    StepConfirm,
    #[serde(alias = "dry-run")]
    DryRun,
    Guide,
}

impl ExecutionMode {
    pub fn is_stricter_than(self, current: Self) -> bool {
        self > current
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionPacing {
    Calm,
    #[default]
    Standard,
    Fast,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownTextFocus {
    #[default]
    Block,
    Confirm,
}

/// Stamped at ingress, never deserialized from a tool call or IPC payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandOrigin {
    Cli,
    Tui,
    LocalText,
    ProvisionalSpeech,
    CommittedSpeech,
    Model,
    Mcp,
    Acp,
    Companion,
}

impl CommandOrigin {
    pub fn can_remember(self) -> bool {
        matches!(
            self,
            Self::Cli | Self::Tui | Self::LocalText | Self::CommittedSpeech
        )
    }
}

/// Terminal results only. Admission and pending reviews retain the execution grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    /// Verified successful completion, eligible for the companion's Done state.
    Completed,
    Planned,
    AppliedUnverified,
    Cancelled,
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Brain,
    Desktop,
    Audio,
    Presentation,
    Control,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Configuration,
    Unsupported,
    Unavailable,
    Transport,
    Protocol,
    Deadline,
    Cancelled,
    Rejected,
    Failed,
}

/// Closed diagnostics for one command. Provider descriptions are never wire fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureDetail {
    pub stage: FailureStage,
    pub kind: FailureKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_error: Option<i32>,
}

impl FailureDetail {
    fn new(stage: FailureStage, kind: FailureKind) -> Self {
        Self {
            stage,
            kind,
            http_status: None,
            rpc_code: None,
            os_error: None,
        }
    }

    fn from_model(error: &ModelError) -> Self {
        use FailureKind::*;
        let kind = match error {
            ModelError::Unsupported(_) => Unsupported,
            ModelError::Config(_) | ModelError::MissingEnv { .. } => Configuration,
            ModelError::Unavailable(_) => Unavailable,
            ModelError::Transport(_) | ModelError::Http { .. } | ModelError::Io { .. } => Transport,
            ModelError::Protocol(_) | ModelError::Rpc { .. } => Protocol,
            ModelError::DeadlineExceeded => Deadline,
            ModelError::Cancelled => Cancelled,
        };
        let mut detail = Self::new(FailureStage::Brain, kind);
        match error {
            ModelError::Http { status, .. } => detail.http_status = Some(*status),
            ModelError::Rpc { code, .. } => detail.rpc_code = Some(*code),
            ModelError::Io { os_error, .. } => detail.os_error = Some(*os_error),
            _ => {}
        }
        detail
    }

    fn from_control(error: &ControlError) -> Self {
        use FailureStage::*;
        match error {
            ControlError::Model(e) => Self::from_model(e),
            ControlError::Audio(_) => Self::new(Audio, FailureKind::Failed),
            ControlError::Overlay(_) => Self::new(Presentation, FailureKind::Failed),
            ControlError::Desktop(DesktopError::Unavailable(_)) => {
                Self::new(Desktop, FailureKind::Unavailable)
            }
            ControlError::Desktop(_) => Self::new(Desktop, FailureKind::Failed),
            _ => Self::new(Control, FailureKind::Rejected),
        }
    }
}

pub(crate) struct CommandReport {
    pub outcome: CommandOutcome,
    pub failure: Option<FailureDetail>,
}

impl Default for CommandReport {
    fn default() -> Self {
        Self {
            outcome: CommandOutcome::Completed,
            failure: None,
        }
    }
}

impl CommandOutcome {
    pub fn is_success(self) -> bool {
        self == Self::Completed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionResetReason {
    UserRequested,
    ProfileChanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionResetOutcome {
    Reset {
        session_id: String,
        reason: SessionResetReason,
    },
    ReviewActive,
    AgentPermissionActive,
}

/// Keep the original generation and scene revision across asynchronous work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub session_id: String,
    pub generation_id: u64,
    pub seq: u64,
    pub command_id: String,
    pub observation_id: Option<u64>,
    pub scene_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Action,
    SceneDelta,
    SemanticAction,
}

pub type Fragment = String;
pub type Reason = String;

pub(crate) const STILL_EXPORT_UNAVAILABLE: &str = "Still export unavailable";

/// Local operator feedback only. A notice never contains the exported artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StillExportNotice {
    Reviewing,
    Saving,
    Saved,
    Failed,
    Unavailable,
}

impl StillExportNotice {
    pub fn message_key(self) -> crate::i18n::MsgKey {
        use crate::i18n::MsgKey::*;
        match self {
            Self::Reviewing => ReviewStillExport,
            Self::Saving => StillExportSaving,
            Self::Saved => StillExportSaved,
            Self::Failed => StillExportFailed,
            Self::Unavailable => StillExportUnavailable,
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Update {
    #[serde(skip)]
    StillExport,
    Begin(Kind),
    Delta(Fragment),
    Ready(Action),
    Block(ActionBlock),
    Cancelled(Reason),
    SceneDelta {
        base_revision: u64,
        changes: Vec<OverlayShape>,
    },
    SemanticAction {
        intent: String,
        target: String,
        expected_effect: String,
    },
}

impl std::fmt::Debug for Update {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::StillExport { .. } => "Update::StillExport",
            Self::Begin { .. } => "Update::Begin",
            Self::Delta { .. } => "Update::Delta",
            Self::Ready { .. } => "Update::Ready",
            Self::Block { .. } => "Update::Block",
            Self::Cancelled { .. } => "Update::Cancelled",
            Self::SceneDelta { .. } => "Update::SceneDelta",
            Self::SemanticAction { .. } => "Update::SemanticAction",
        })
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Move {
        target: Target,
    },
    Click {
        target: Target,
        button: MouseButton,
        count: u8,
    },
    Drag {
        from: Target,
        to: Target,
    },
    Scroll {
        target: Target,
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Text(String),
    Inspect {
        target: Option<Target>,
    },
    Wait(Duration),
    Stop,
    Circle {
        center: NormPoint,
        radius_px: f64,
    },
    Box {
        bounds: Rect,
    },
    Arrow {
        from: NormPoint,
        to: NormPoint,
    },
    Label {
        at: NormPoint,
        text: String,
    },
    Clear,
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Move { .. } => "Action::Move",
            Self::Click { .. } => "Action::Click",
            Self::Drag { .. } => "Action::Drag",
            Self::Scroll { .. } => "Action::Scroll",
            Self::Key { .. } => "Action::Key",
            Self::Text { .. } => "Action::Text",
            Self::Inspect { .. } => "Action::Inspect",
            Self::Wait { .. } => "Action::Wait",
            Self::Stop { .. } => "Action::Stop",
            Self::Circle { .. } => "Action::Circle",
            Self::Box { .. } => "Action::Box",
            Self::Arrow { .. } => "Action::Arrow",
            Self::Label { .. } => "Action::Label",
            Self::Clear { .. } => "Action::Clear",
        })
    }
}

/// A pinned pixel and its optional target box in virtual desktop coordinates.
pub type ResolvedTarget = HudTarget;

/// Targets are pinned in virtual desktop pixels on one authoritative capture.
/// No variant can send a query back to the motor after confirmation.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedAction {
    pub observation_id: u64,
    pub bounds: Rect,
    pub step: ResolvedStep,
}

impl std::fmt::Debug for ResolvedAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedAction")
            .field("step", &self.step)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum ResolvedStep {
    StillExport,
    Move(ResolvedTarget),
    Click {
        target: ResolvedTarget,
        button: MouseButton,
        count: u8,
    },
    Drag {
        from: ResolvedTarget,
        to: ResolvedTarget,
    },
    Scroll {
        target: ResolvedTarget,
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Text(String),
    Wait(Duration),
    LaunchApp(String),
    OpenUrl(String),
    FocusWindow(String),
}

impl std::fmt::Debug for ResolvedStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::StillExport { .. } => "ResolvedStep::StillExport",
            Self::Move { .. } => "ResolvedStep::Move",
            Self::Click { .. } => "ResolvedStep::Click",
            Self::Drag { .. } => "ResolvedStep::Drag",
            Self::Scroll { .. } => "ResolvedStep::Scroll",
            Self::Key { .. } => "ResolvedStep::Key",
            Self::Text { .. } => "ResolvedStep::Text",
            Self::Wait { .. } => "ResolvedStep::Wait",
            Self::LaunchApp { .. } => "ResolvedStep::LaunchApp",
            Self::OpenUrl { .. } => "ResolvedStep::OpenUrl",
            Self::FocusWindow { .. } => "ResolvedStep::FocusWindow",
        })
    }
}

impl ResolvedAction {
    pub fn preview(&self) -> Option<ConfirmPreview> {
        match self.step {
            ResolvedStep::Move(target)
            | ResolvedStep::Click { target, .. }
            | ResolvedStep::Scroll { target, .. } => Some(ConfirmPreview::target(target)),
            ResolvedStep::Drag { from, to } => Some(ConfirmPreview::drag(from.point, to.point)),
            _ => None,
        }
    }

    pub fn planned(&self) -> ResultMsg {
        if matches!(self.step, ResolvedStep::StillExport) {
            return ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into());
        }
        ResultMsg::Planned {
            observation_id: self.observation_id,
            preview: self.preview(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    Allow,
    /// Expiry cancels the pending action. Only the matching HUD review can confirm.
    Review {
        deadline: Instant,
        review_id: u64,
    },
    Block(Reason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResultMsg {
    StillExported {
        observation_id: u64,
    },
    Block(BlockOutcome),
    Planned {
        observation_id: u64,
        preview: Option<ConfirmPreview>,
    },
    /// Input already occurred. A failed follow-up capture must not trigger a retry.
    AppliedUnverified {
        receipt: Receipt,
        reason: Reason,
    },
    Executed {
        receipt: Receipt,
        timings: Timings,
    },
    Verified(Evidence),
    Failed(Reason),
    Nack {
        reason: Reason,
        current_generation: u64,
        current_revision: u64,
    },
}

impl ResultMsg {
    /// Shared structured tool output. Presentation labels and input text stay local.
    pub fn wire_payload(&self) -> serde_json::Value {
        use serde_json::json;
        match self {
            Self::StillExported { observation_id } => {
                json!({"status":"still_exported","observation_id":observation_id})
            }
            Self::Block(
                outcome @ BlockOutcome::Aborted {
                    completed_steps,
                    reason,
                    ..
                },
            ) if reason == crate::ui_copy::ERR_REVIEW_UNAVAILABLE => json!({
                "status":"failed","code":"confirmation_unavailable","review_required":true,"executed":false,
                "retryable":false,"completed_steps":completed_steps,"outcome":outcome
            }),
            Self::Block(outcome) => json!({"status":"block", "outcome":outcome}),
            Self::Planned { observation_id, .. } => json!({
                "status":"planned", "observation_id":observation_id
            }),
            Self::AppliedUnverified { receipt, reason } => json!({
                "status":"applied_unverified", "observation_id":receipt.observation_id,
                "reason":reason, "retryable":false
            }),
            Self::Executed { receipt, timings } => json!({
                "status":"executed", "observation_id":receipt.observation_id,
                "queued_ms":timings.queued.as_millis(), "grounding_ms":timings.grounding.map(|t| t.as_millis()),
                "execution_ms":timings.execution.as_millis()
            }),
            Self::Verified(evidence) => json!({
                "status":"verified", "observation_id":evidence.observation_id,
                "verdict":evidence.verdict, "elapsed_ms":evidence.elapsed.as_millis()
            }),
            Self::Failed(reason) if reason == crate::ui_copy::ERR_REVIEW_UNAVAILABLE => json!({
                "status":"failed", "reason":reason, "code":"confirmation_unavailable",
                "review_required":true, "executed":false, "retryable":false
            }),
            Self::Failed(reason) => json!({"status":"failed", "reason":reason}),
            Self::Nack {
                reason,
                current_generation,
                current_revision,
            } => json!({
                "status":"nack", "reason":reason, "current_generation":current_generation,
                "current_revision":current_revision
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timings {
    pub queued: Duration,
    pub grounding: Option<Duration>,
    pub execution: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub observation_id: u64,
    pub verdict: Verdict,
    pub elapsed: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Ready,
    Listening,
    Running,
    Paused,
    Editing,
    Reviewing,
    Terminated,
}

/// Read-only output for a local session. Transports choose how to display it.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    State(SessionState),
    Text(String),
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseCause {
    Operator,
    PhysicalTakeover,
    ExternalInput,
    MonitorLost,
    NoProgress,
    Review(ReviewRejection),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRejection {
    FocusChanged,
    DisplayChanged,
    TargetChanged,
    EvidenceUnavailable,
    Expired,
    Withdrawn,
    AuthorityLost,
    EntryBlocked,
}

impl PauseCause {
    pub fn message_key(self) -> crate::i18n::MsgKey {
        use crate::i18n::MsgKey::*;
        use ReviewRejection::*;
        match self {
            Self::Operator => StatusPaused,
            Self::PhysicalTakeover => PausePhysicalInput,
            Self::ExternalInput => PauseExternalInput,
            Self::MonitorLost => PauseMonitorLost,
            Self::NoProgress => PauseNoProgress,
            Self::Review(reason) => match reason {
                FocusChanged => ReviewFocusChanged,
                DisplayChanged => ReviewDisplayChanged,
                TargetChanged => ReviewTargetChanged,
                EvidenceUnavailable => ReviewEvidenceUnavailable,
                Expired => ReviewExpired,
                Withdrawn => ReviewWithdrawn,
                AuthorityLost => ReviewAuthorityLost,
                EntryBlocked => ReviewEntryBlocked,
            },
        }
    }
}

/// Keep denials as their original reason code on the status wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PolicyRestriction {
    Deny(PolicyReason),
    RequireReview {
        source: policy::ReviewSource,
        reason: policy::ReviewReason,
    },
}

// Supervision reports effective availability. Keep accepting the earlier
// "disabled" spelling from peers that exposed the internal tap state.
#[derive(Deserialize)]
#[serde(remote = "crate::overlay::FrameTapState", rename_all = "snake_case")]
enum TapAvailability {
    #[serde(alias = "unavailable")]
    Disabled,
    Available,
    Sharing,
    Revoked,
}

impl TapAvailability {
    fn serialize<S: serde::Serializer>(
        state: &crate::overlay::FrameTapState,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() && *state == crate::overlay::FrameTapState::Disabled {
            serializer.serialize_str("unavailable")
        } else {
            state.serialize(serializer)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisionStatus {
    pub surface: SurfaceKind,
    pub external_working: bool,
    pub hold: HoldState,
    pub hud_visible: bool,
    pub confirmation_available: bool,
    #[serde(with = "TapAvailability")]
    pub frame_tap: crate::overlay::FrameTapState,
    pub companion: crate::config::CompanionSettings,
    pub companion_connected: bool,
    pub speech_gate: Option<crate::models::VoiceGateState>,
    pub policy_reason: Option<PolicyRestriction>,
}

impl SupervisionStatus {
    pub fn messages(&self) -> impl Iterator<Item = crate::i18n::MsgKey> {
        use crate::{i18n::MsgKey::*, models::VoiceGateState, overlay::FrameTapState};
        [
            self.policy_reason.map(|restriction| match restriction {
                PolicyRestriction::Deny(reason) => reason.message_key(),
                PolicyRestriction::RequireReview { reason, .. } => match reason {
                    policy::ReviewReason::UnknownFocus => ReviewUnknownFocus,
                    policy::ReviewReason::ActionRestricted => PolicyReviewActionRestricted,
                    policy::ReviewReason::EvaluatorRequested => PolicyReviewEvaluatorRequested,
                },
            }),
            match self.hold {
                HoldState::Held => Some(ExternalHeld),
                HoldState::Releasing | HoldState::ReleasePending => Some(ExternalReleasePending),
                _ if self.external_working => Some(ExternalWorking),
                _ => None,
            },
            match self.frame_tap {
                FrameTapState::Sharing => Some(FrameTapSharing),
                FrameTapState::Revoked => Some(FrameTapRevoked),
                _ => None,
            },
            if !self.hud_visible {
                Some(HudAutoHidden)
            } else if !self.confirmation_available {
                Some(ConfirmationUnavailable)
            } else {
                None
            },
            self.companion
                .enabled
                .then_some(if self.companion_connected {
                    CompanionConnected
                } else {
                    CompanionDisconnected
                }),
            self.speech_gate.map(|gate| match gate {
                VoiceGateState::Open => SpeechGateOpen,
                VoiceGateState::Closed => SpeechGateClosed,
                VoiceGateState::Stale => SpeechGateStale,
            }),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervision: Option<SupervisionStatus>,
    pub state: SessionState,
    pub session_id: String,
    pub generation_id: u64,
    pub scene_revision: u64,
    pub observation_id: Option<u64>,
    pub next_seq: u64,
    pub review_id: Option<u64>,
    #[serde(default)]
    pub execution_epoch: ExecutionEpoch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_owner: Option<GrantOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_cause: Option<PauseCause>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub error_pause: bool,
}

pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug)]
pub struct ControlConfig {
    pub max_hold_ms: u16,
    pub policy: crate::config::PolicySettings,
    pub privacy: crate::config::PrivacySettings,
    pub session_events: crate::config::SessionEventSettings,
    pub frame_tap: crate::config::FrameTapSettings,
    pub companion: crate::config::CompanionSettings,
    pub surface: crate::config::SurfaceSettings,
    pub screenshots: crate::config::ScreenshotSettings,
    pub interrupt_on_external_input: bool,
    pub unknown_text_focus: UnknownTextFocus,
    pub conversational_pointing: bool,
    pub memory: crate::config::MemoryConfig,
    pub execution_mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub action_block_enabled: bool,
    pub motion_trail: bool,
    pub wake_enabled: bool,
    pub wake_words: Vec<String>,
    pub early_asr_ms: u64,
    pub min_silence_ms: u64,
    pub min_speech_ms: u64,
    pub max_session_micro_usd: Option<u64>,
    pub deadband_px: f64,
    /// Retained for source compatibility. Physical stop always uses 350 ms.
    pub double_escape_window: Duration,
    pub review_timeout: Duration,
    pub model_timeout: Duration,
    pub capture: CaptureRequest,
}

const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(350);

impl Default for ControlConfig {
    fn default() -> Self {
        Self::from(&crate::config::ControlSettings::default())
    }
}

impl From<&crate::config::AppConfig> for ControlConfig {
    fn from(app: &crate::config::AppConfig) -> Self {
        Self {
            policy: app.policy.clone(),
            privacy: app.privacy.clone(),
            session_events: app.session_events.clone(),
            frame_tap: app.frame_tap.clone(),
            companion: app.companion.clone(),
            surface: app.surface.clone(),
            screenshots: app.screenshots.clone(),
            memory: app.memory.clone(),
            motion_trail: app.ui.motion_trail,
            ..Self::from(&app.control)
        }
    }
}

impl From<&crate::config::ControlSettings> for ControlConfig {
    fn from(settings: &crate::config::ControlSettings) -> Self {
        Self {
            max_hold_ms: settings.max_hold_ms,
            policy: Default::default(),
            privacy: Default::default(),
            session_events: Default::default(),
            frame_tap: Default::default(),
            companion: Default::default(),
            surface: Default::default(),
            screenshots: Default::default(),
            memory: Default::default(),
            interrupt_on_external_input: settings.interrupt_on_external_input,
            unknown_text_focus: settings.unknown_text_focus,
            conversational_pointing: settings.conversational_pointing,
            execution_mode: settings.execution_mode,
            pacing: settings.pacing,
            action_block_enabled: settings.action_block_enabled,
            motion_trail: false,
            wake_enabled: settings.wake_enabled,
            wake_words: settings.wake_words.clone(),
            early_asr_ms: settings.early_asr_ms,
            min_silence_ms: settings.min_silence_ms,
            min_speech_ms: settings.min_speech_ms,
            max_session_micro_usd: settings.max_session_micro_usd,
            deadband_px: 6.,
            double_escape_window: DOUBLE_ESCAPE_WINDOW,
            review_timeout: Duration::from_secs(10),
            model_timeout: Duration::from_secs(settings.model_timeout_secs.unwrap_or(60)),
            capture: CaptureRequest {
                monitor_id: settings.monitor_id.clone(),
                ..Default::default()
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointingCue {
    pub observation_id: u64,
    pub point: Option<NormPoint>,
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("Review rejected ({0:?})")]
    ReviewRejected(ReviewRejection),
    #[error("Control session is unavailable")]
    Unavailable,
    #[error("Action blocked by session state")]
    Blocked(SessionState),
    #[error("Control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("Invalid control request: {0}")]
    InvalidRequest(String),
    #[error("roi must fit inside the display bounds in virtual desktop pixels")]
    InvalidRoi {
        monitor_id: Option<String>,
        bounds: Rect,
    },
    #[error(transparent)]
    Desktop(#[from] DesktopError),
    #[error(transparent)]
    Overlay(#[from] OverlayError),
    #[error(transparent)]
    Audio(#[from] AudioError),
    #[error(transparent)]
    Model(#[from] ModelError),
}

pub(crate) fn blocked(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Paused
            | SessionState::Terminated
            | SessionState::Editing
            | SessionState::Reviewing
    )
}

type Submission = (ResultMsg, Option<Observation>);
type Reply<T> = oneshot::Sender<Result<T, ControlError>>;

enum CommandReply {
    Accepted(Reply<()>),
    Terminal(Reply<CommandReport>),
}

impl CommandReply {
    fn reject(self, error: ControlError) {
        match self {
            Self::Accepted(tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Terminal(tx) => {
                let _ = tx.send(Err(error));
            }
        }
    }
}

// Session controls stay available while a serialized desktop operation is pending.
enum Control {
    Connect(
        crate::surface::ConnectionScope,
        Reply<crate::surface::LocalConnection>,
    ),
    TapSharing(u64, Reply<()>),
    Disconnect(u64),
    External(Box<crate::host::ExternalRequest>, owner::external::Response),
    ObservationAccess(crate::host::ClientId, Reply<crate::host::ObservationAccess>),
    Semantic(
        Box<crate::host::observation::SemanticSource>,
        Box<crate::desktop::SemanticSnapshot>,
        Reply<()>,
    ),
    Delivered(
        crate::host::ClientId,
        u64,
        Option<crate::host::DeliveredView>,
        Reply<crate::desktop::ObservationViewport>,
    ),
    Adapter(Box<crate::surface::external::AdapterMessage>, Reply<()>),
    ReleaseAll(Reply<()>),
    Status(Reply<ControlStatus>),
    ClientStatus(Reply<(ControlStatus, Option<StillExportNotice>)>),
    Events(Reply<crate::session_events::EventReader>),
    Subscribe(Reply<broadcast::Receiver<SessionEvent>>),
    Command(CommandOrigin, String, CommandReply),
    ResetSession(SessionResetReason, Reply<SessionResetOutcome>),
    Pause(PauseCause, Reply<()>),
    SetExecutionMode(ExecutionMode, Reply<()>),
    SetPacing(ActionPacing, Reply<()>),
    SetMotionTrail(bool, Reply<()>),
    SetMuted(bool, Reply<()>),
    ReloadMemory(Reply<()>),
    Stop(Reply<()>),
    Interrupt(Envelope, Update, Reply<Submission>),
    Cancel(u64, Reply<()>),
    BeginEdit(Reply<()>),
    Resume(Reply<()>),
    ReconnectMonitor(Reply<()>),
    AcquireGrant(
        GrantOwner,
        Option<std::time::Duration>,
        Reply<Result<GrantLease, GrantOwner>>,
    ),
    ReleaseGrant(GrantId, Option<Reply<()>>),
}

enum Request {
    Observe(CaptureRequest, Option<Rect>, Reply<Observation>),
    Submit(
        Instant,
        Option<GrantOwner>,
        Envelope,
        Update,
        SubmitOptions,
        Reply<Submission>,
    ),
}

/// Read-only outcome of a physical confirmation attempt.
pub type ReviewOutcome = (u64, Result<ResultMsg, Arc<ControlError>>);

/// Optional process-level adapters injected by the executable or daemon host.
#[derive(Clone, Default)]
pub struct ControlRuntime {
    pub voice_output: Option<Arc<dyn crate::models::VoiceOutput>>,
    pub pricing: Option<Arc<dyn Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync>>,
    pub session_meter: Option<crate::models::SessionMeter>,
    pub telemetry: Option<(Arc<dyn crate::telemetry::TelemetrySink>, String, String)>,
    pub tray: Option<Arc<dyn crate::tray::TrayHost>>,
    pub handle_panel_locally: bool,
}

/// Clones address the same owner. Only start_control creates a session.
#[derive(Clone, Debug)]
pub struct ControlHandle {
    pub(crate) interrupt_on_external_input: bool,
    brain_disabled: bool,
    controls: mpsc::Sender<Control>,
    requests: mpsc::Sender<Request>,
    outcomes: broadcast::Sender<ReviewOutcome>,
}

pub async fn start_control(
    config: ControlConfig,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    audio: Option<Arc<dyn AudioBackend>>,
    models: ModelBundle,
) -> Result<ControlHandle, ControlError> {
    ControlHandle::start_with_runtime(
        config,
        desktop,
        overlay,
        audio,
        models,
        ControlRuntime::default(),
    )
    .await
}

impl ControlHandle {
    pub async fn start_with_runtime(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        runtime: ControlRuntime,
    ) -> Result<Self, ControlError> {
        ControlValidation::model_timeout(config.model_timeout)?;
        if config.memory.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.text.chars().count() > crate::config::MemoryStore::MAX_CHARS
        }) {
            return Err(ControlError::InvalidRequest(
                "Memory exceeds the durable reference budget".into(),
            ));
        }
        if !(1..=crate::config::HARD_MAX_HOLD_MS).contains(&config.max_hold_ms) {
            return Err(ControlError::InvalidRequest(
                "control.max_hold_ms must be between 1 and 1000".into(),
            ));
        }
        if !config.deadband_px.is_finite() || config.deadband_px < 0. {
            return Err(ControlError::InvalidRequest(
                "Invalid pointer deadband".into(),
            ));
        }
        let binding = desktop.binding();
        let external = config.surface.source == crate::config::SurfaceSource::External;
        if external != (binding.kind != SurfaceKind::Native)
            || (external
                && desktop.external().is_none_or(|(s, _)| {
                    s.binding() != binding.reference || s.capabilities().kind != binding.kind
                }))
            || (binding.kind == SurfaceKind::ExternalControl
                && !config
                    .surface
                    .external
                    .as_ref()
                    .is_some_and(|s| s.allow_control))
        {
            return Err(ControlError::InvalidRequest("adapter_unavailable".into()));
        }
        desktop.configure_exclusions(&config.privacy.excluded_apps)?;
        let (controls, control_rx) = mpsc::channel(32);
        let (requests, request_rx) = mpsc::channel(32);
        // Subscribe synchronously so a broadcast backend cannot lose a stop
        // between handle delivery and the first poll of the owner task.
        let inputs = desktop.events();
        let hud = overlay.events();
        let interrupt_on_external_input = config.interrupt_on_external_input;
        let brain_disabled = crate::models::brain::is_disabled(&models.brain);
        let mut owner = owner::Owner::new(config, desktop, overlay, audio, models, runtime);
        let outcomes = owner.outcomes.clone();
        owner.listen();
        owner.present().await?;
        owner.refresh_local_panel();
        tokio::spawn(owner.run(control_rx, request_rx, inputs, hud));
        Ok(Self {
            interrupt_on_external_input,
            brain_disabled,
            controls,
            requests,
            outcomes,
        })
    }
}

async fn ask<T, M>(
    sender: &mpsc::Sender<M>,
    message: impl FnOnce(Reply<T>) -> M,
) -> Result<T, ControlError> {
    let (tx, rx) = oneshot::channel();
    sender
        .send(message(tx))
        .await
        .map_err(|_| ControlError::Unavailable)?;
    rx.await.map_err(|_| ControlError::Unavailable)?
}

impl ControlHandle {
    pub async fn events(&self) -> Result<broadcast::Receiver<SessionEvent>, ControlError> {
        ask(&self.controls, Control::Subscribe).await
    }

    pub async fn status(&self) -> Result<ControlStatus, ControlError> {
        ask(&self.controls, Control::Status).await
    }

    /// The implicit MCP envelope must name the client's view during dialogue.
    pub(crate) async fn client_status(
        &self,
    ) -> Result<(ControlStatus, Option<StillExportNotice>), ControlError> {
        ask(&self.controls, Control::ClientStatus).await
    }

    pub(crate) async fn connect_local(
        &self,
        scope: crate::surface::ConnectionScope,
    ) -> Result<crate::surface::LocalConnection, ControlError> {
        ask(&self.controls, |tx| Control::Connect(scope, tx)).await
    }
    pub(crate) async fn tap_sharing(&self, id: u64) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::TapSharing(id, tx)).await
    }
    pub(crate) async fn disconnect_local(&self, id: u64) {
        let _ = self.controls.send(Control::Disconnect(id)).await;
    }
    pub async fn session_events(&self) -> Result<crate::session_events::EventReader, ControlError> {
        ask(&self.controls, Control::Events).await
    }

    pub async fn observe(&self, request: CaptureRequest) -> Result<Observation, ControlError> {
        ask(&self.requests, |tx| Request::Observe(request, None, tx)).await
    }

    /// Validate the requested crop before publishing the full action frame.
    pub async fn observe_roi(
        &self,
        request: CaptureRequest,
        roi: Rect,
    ) -> Result<Observation, ControlError> {
        ask(&self.requests, |tx| {
            Request::Observe(request, Some(roi), tx)
        })
        .await
    }

    /// Compatibility entry point: acknowledge a prompt once its stream opens.
    pub async fn command(&self, text: String) -> Result<(), ControlError> {
        ask(&self.controls, |tx| {
            Control::Command(CommandOrigin::LocalText, text, CommandReply::Accepted(tx))
        })
        .await
    }

    /// A grant holder waits through review, tool feedback and playback.
    pub async fn command_with_origin(
        &self,
        origin: CommandOrigin,
        text: String,
    ) -> Result<CommandOutcome, ControlError> {
        Ok(self.command_report(origin, text).await?.outcome)
    }

    pub(crate) async fn command_report(
        &self,
        origin: CommandOrigin,
        text: String,
    ) -> Result<CommandReport, ControlError> {
        ask(&self.controls, |tx| {
            Control::Command(origin, text, CommandReply::Terminal(tx))
        })
        .await
    }

    pub async fn reset_session(
        &self,
        reason: SessionResetReason,
    ) -> Result<SessionResetOutcome, ControlError> {
        ask(&self.controls, |tx| Control::ResetSession(reason, tx)).await
    }

    /// A proposal requiring review returns a Nack without applying it. Only a
    /// matching local confirmation can resume that specific proposal. When the
    /// active overlay does not support local confirmation
    /// (`!supports_confirmation()`), confirmation-gated proposals return
    /// [`ResultMsg::Failed`] immediately without entering
    /// [`SessionState::Reviewing`] or applying input.
    pub async fn submit(
        &self,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        self.submit_with_options(None, envelope, update, SubmitOptions::default())
            .await
            .map(|(msg, _)| msg)
    }

    /// Acquires `owner` inside [`Authority`] for the duration of the submission (including
    /// pending desktop review if one opens) and releases it once settled.
    pub async fn submit_with_owner(
        &self,
        owner: GrantOwner,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        self.submit_with_options(Some(owner), envelope, update, SubmitOptions::default())
            .await
            .map(|(msg, _)| msg)
    }

    pub(crate) async fn submit_with_options(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
        options: SubmitOptions,
    ) -> Result<Submission, ControlError> {
        options
            .validate(owner, &update)
            .map_err(|e| ControlError::InvalidRequest(e.to_string()))?;
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            return ask(&self.controls, |tx| {
                Control::Interrupt(envelope, update, tx)
            })
            .await;
        }
        let queued_at = Instant::now();
        ask(&self.requests, |tx| {
            Request::Submit(queued_at, owner, envelope, update, options, tx)
        })
        .await
    }

    pub async fn acquire_grant(
        &self,
        owner: GrantOwner,
        ttl: Option<std::time::Duration>,
    ) -> Result<Result<GrantLease, GrantOwner>, ControlError> {
        ask(&self.controls, |tx| Control::AcquireGrant(owner, ttl, tx)).await
    }

    pub async fn release_grant(&self, id: GrantId) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::ReleaseGrant(id, Some(tx))).await
    }

    pub fn try_release_grant(&self, id: GrantId) {
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) =
            self.controls.try_send(Control::ReleaseGrant(id, None))
        {
            let controls = self.controls.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = controls.send(msg).await;
                });
            }
        }
    }

    /// Observing review results grants no authority to approve a proposal.
    ///
    /// ```compile_fail
    /// async fn forge(handle: &deskdive::control::ControlHandle) {
    ///     handle.confirm_review(1).await.unwrap();
    /// }
    /// ```
    pub fn review_outcomes(&self) -> broadcast::Receiver<ReviewOutcome> {
        self.outcomes.subscribe()
    }

    pub async fn cancel_review(&self, review_id: u64) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::Cancel(review_id, tx)).await
    }

    pub async fn begin_edit(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::BeginEdit).await
    }

    /// Reopen a failed backend stream. Resuming still requires a physical
    /// event from the replacement monitor and a separate resume request.
    pub async fn reconnect_monitor(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::ReconnectMonitor).await
    }

    pub async fn resume(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::Resume).await
    }

    pub async fn pause(&self) -> Result<(), ControlError> {
        self.pause_for(PauseCause::Operator).await
    }

    pub(crate) async fn pause_for(&self, cause: PauseCause) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::Pause(cause, tx)).await
    }

    pub async fn set_execution_mode(&self, mode: ExecutionMode) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetExecutionMode(mode, tx)).await
    }

    pub async fn set_pacing(&self, pacing: ActionPacing) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetPacing(pacing, tx)).await
    }

    pub async fn set_motion_trail(&self, enabled: bool) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetMotionTrail(enabled, tx)).await
    }

    pub async fn set_muted(&self, muted: bool) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetMuted(muted, tx)).await
    }

    pub async fn reload_memory(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::ReloadMemory).await
    }

    pub async fn stop(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::Stop).await
    }
}
