//! Shared streaming contracts. Each stream belongs to one generation.

use std::{collections::BTreeMap, fmt, sync::Arc, time::Duration};

use futures::{future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::control::{CommandOrigin, Envelope, ExecutionMode, ResultMsg, Update};
use crate::desktop::{MouseButton, NormPoint, Observation, PointerState, Rect};

pub mod aggregate;
pub mod brain;
pub mod catalog;
pub mod decider;
pub mod exchange;
pub mod motor;
pub mod routing;
pub mod speech;
pub mod verify;
pub mod voice_output;
pub mod wire;

pub use brain::{
    ContinuationTrigger, ImagePrerequisite, InteractiveCapabilities, NegotiatedSession, UsageScope,
};
pub use catalog::{
    BrainPlan, Capabilities as RouteCapabilities, CapabilityRole, Catalog, CredentialRef,
    DecisionPlan, DisclosureTier, Endpoint, EnginePresetId, ExchangeKind, MotorPlan, ResolvedRoute,
    RoutePlan, SessionMeter, SpeechPlan, SpendReservation, Tariff, UsageEvent, UsageSink,
    VerificationPlan, WireProtocol,
};
pub use decider::{
    AddressabilityVerdict, ConditionInput, ConditionVerdict, Decider, LocalDecider, NoopDecider,
    RerankInput, RerankVerdict, RiskEscalation, RiskInput, VerifyFramesInput,
};
pub use exchange::{
    ExchangeRef, FrameDelivery, FrameRecipient, FrameView, LifecycleAck, LifecycleCapabilities,
    LifecycleOperation, PendingVisualContinuation, ResponseBinding,
};
pub use voice_output::VoiceOutput;

pub type Input<T> = BoxStream<'static, T>;
pub type Output<T> = BoxStream<'static, Result<T, ModelError>>;

pub trait Speech: Send + Sync {
    /// Only a gate downstream of the local Stop detector may opt in.
    /// A default hint closes forwarding on disconnect or registration change.
    fn voice_gate_hint(&self, _hint: VoiceGateHint) -> bool {
        false
    }

    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent>;
}

pub trait Brain: Send + Sync {
    fn check_memory_reload(&self) -> Result<(), ModelError> {
        Ok(())
    }

    fn supports_pointing(&self) -> bool {
        false
    }

    /// A routed provider sets the per-turn budget. Unbound brains use the owner's default.
    fn turn_timeout(&self) -> Option<Duration> {
        None
    }

    /// Called after streams drain on a true session change. A prompt epoch
    /// rotation does not retire the transcript or reset cumulative usage.
    fn retire_session<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    /// Cumulative usage across completed requests, including retired prompt epochs.
    fn usage(&self) -> brain::Usage {
        brain::Usage::default()
    }

    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent>;
}

pub trait Motor: Send + Sync {
    fn run(
        &self,
        ctx: Ctx,
        goal: MotorGoal,
        observations: Input<Observation>,
    ) -> Output<MotorEvent>;
}

pub trait Verify: Send + Sync {
    fn assess(&self, ctx: Ctx, check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>>;
}

/// Reads the owner's cumulative cost immediately before a paid attempt.
#[derive(Clone)]
pub struct BudgetGuard(Arc<dyn Fn() -> bool + Send + Sync>);

impl BudgetGuard {
    pub fn new(check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }

    pub fn exceeded(&self) -> bool {
        (self.0)()
    }
}

impl fmt::Debug for BudgetGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BudgetGuard")
    }
}

#[derive(Clone, Debug)]
pub struct Ctx {
    pub budget: Option<BudgetGuard>,
    pub memory: crate::config::MemoryConfig,
    pub execution_mode: ExecutionMode,
    /// Owner-stamped ingress metadata. Tool requests never inherit this authority.
    pub command_origin: Option<CommandOrigin>,
    pub session_id: String,
    pub generation_id: u64,
    pub deadline: Instant,
    pub cancellation_token: CancellationToken,
}

impl Ctx {
    fn check_budget(&self) -> Result<(), ModelError> {
        if self.budget.as_ref().is_some_and(BudgetGuard::exceeded) {
            return Err(ModelError::Unavailable(
                "Session spending limit reached".into(),
            ));
        }
        Ok(())
    }
}

/// A live stream can span multiple turns within a generation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TurnAuthority {
    pub session_id: String,
    pub generation_id: u64,
    pub turn_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnectionId(#[serde(with = "crate::decimal")] pub u64);

/// Provider call IDs can be reused on another socket or in a later turn.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallKey {
    pub connection_id: ConnectionId,
    pub turn: TurnAuthority,
    pub call_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OutputId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlaybackKey {
    pub epoch: brain::history::EpochId,
    pub output_id: OutputId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackPrecision {
    Confirmed,
    Estimated,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UtteranceId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpeechRevision(pub u64);

impl TurnAuthority {
    /// Turn IDs are local to the opened stream. The first turn is numbered one.
    pub fn first(ctx: &Ctx) -> Self {
        Self {
            session_id: ctx.session_id.clone(),
            generation_id: ctx.generation_id,
            turn_id: 1,
        }
    }
}

/// Signed mono samples. Capture uses 16 kHz and playback uses 24 kHz.
pub type Pcm = Vec<i16>;

/// A companion may only renew forwarding of already captured audio. Apply
/// this hint to the output of keyword::monitor, never to its microphone input.
/// Drop the hint on connection loss and start each registration closed.
#[derive(Clone, Copy, Debug, Default)]
pub struct VoiceGateHint {
    open_since: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceGateState {
    Closed,
    Open,
    Stale,
}

impl VoiceGateHint {
    pub const RENEWAL: Duration = Duration::from_millis(250);
    pub const MAX_AGE: Duration = Duration::from_secs(1);

    pub fn received(open: bool, now: Instant) -> Self {
        Self {
            open_since: open.then_some(now),
        }
    }

    pub fn state(self, now: Instant) -> VoiceGateState {
        match self.open_since {
            None => VoiceGateState::Closed,
            Some(at) if now >= at && now - at < Self::MAX_AGE => VoiceGateState::Open,
            Some(_) => VoiceGateState::Stale,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum SpeechEvent {
    Audio(Pcm),
    EmergencyStop,
    Partial(String),
    Final(String),
    SpeechStarted,
    SpeechEnded,
}

impl std::fmt::Debug for SpeechEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Audio { .. } => "SpeechEvent::Audio",
            Self::EmergencyStop { .. } => "SpeechEvent::EmergencyStop",
            Self::Partial { .. } => "SpeechEvent::Partial",
            Self::Final { .. } => "SpeechEvent::Final",
            Self::SpeechStarted { .. } => "SpeechEvent::SpeechStarted",
            Self::SpeechEnded { .. } => "SpeechEvent::SpeechEnded",
        })
    }
}

// Bound only while opening one controlled microphone. Its raw stop cue must
// remain pollable even when the owner cannot advance the recognizer stream.
tokio::task_local! {
    pub(crate) static SPEECH_STOP: tokio::sync::mpsc::Sender<Result<SpeechEvent, ModelError>>;
}

#[derive(Clone)]
pub enum BrainInput {
    /// Owner requests a drain for a mode or memory change. The adapter may
    /// also initiate a drain itself when it reaches an image/context budget.
    FlushEpoch {
        rotation: brain::EpochRotation,
        replacement: Arc<crate::config::EpochSnapshot>,
    },
    /// Owner-side grant after BarrierReady. The adapter must recheck its
    /// socket, epoch and quiescence before swapping. New work revokes readiness.
    RotateEpoch(brain::EpochRotation),
    Text(String),
    Audio(Pcm),
    Observation {
        observation: Observation,
        scene_revision: u64,
    },
    /// An epoch-bound view of an existing clean observation. None clears the cue.
    Pointing {
        epoch: brain::PromptEpoch,
        observation: Observation,
        scene_revision: u64,
        cue: crate::control::PointingCue,
    },
    ToolResult {
        command_id: String,
        result: ResultMsg,
    },
}

impl std::fmt::Debug for BrainInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::FlushEpoch { .. } => "BrainInput::FlushEpoch",
            Self::RotateEpoch { .. } => "BrainInput::RotateEpoch",
            Self::Text { .. } => "BrainInput::Text",
            Self::Audio { .. } => "BrainInput::Audio",
            Self::Observation { .. } => "BrainInput::Observation",
            Self::Pointing { .. } => "BrainInput::Pointing",
            Self::ToolResult { .. } => "BrainInput::ToolResult",
        })
    }
}

#[derive(Clone, PartialEq)]
pub enum BrainEvent {
    EpochStarted {
        connection_id: ConnectionId,
        prompt_epoch: brain::history::EpochId,
    },
    /// The adapter has drained responses, pending calls/results, image encodes,
    /// cancellation and terminal usage. Re-offer if the owner is still busy.
    BarrierReady(brain::EpochRotation),
    /// The same observation can be uploaded on multiple connections. Tag the
    /// receipt with the epoch that sent it, even if a new one is already live.
    FrameDelivery {
        epoch: brain::PromptEpoch,
        delivery: crate::frame::FrameDelivery,
    },
    /// Full receipt on an Owner-bound stream. Decorated views carry no grounding evidence.
    FrameReceipt {
        epoch: brain::PromptEpoch,
        delivery: FrameDelivery,
    },
    InputTranscript(String),
    TextDelta(String),
    Audio(Pcm),
    Update {
        envelope: Envelope,
        update: Update,
    },
    ToolWithdrawn {
        command_id: String,
        turn_id: u64,
    },
    Interrupted,
    Finished,
}

impl std::fmt::Debug for BrainEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::EpochStarted { .. } => "BrainEvent::EpochStarted",
            Self::BarrierReady { .. } => "BrainEvent::BarrierReady",
            Self::FrameDelivery { .. } => "BrainEvent::FrameDelivery",
            Self::FrameReceipt { .. } => "BrainEvent::FrameReceipt",
            Self::InputTranscript { .. } => "BrainEvent::InputTranscript",
            Self::TextDelta { .. } => "BrainEvent::TextDelta",
            Self::Audio { .. } => "BrainEvent::Audio",
            Self::Update { .. } => "BrainEvent::Update",
            Self::ToolWithdrawn { .. } => "BrainEvent::ToolWithdrawn",
            Self::Interrupted { .. } => "BrainEvent::Interrupted",
            Self::Finished { .. } => "BrainEvent::Finished",
        })
    }
}

/// A point is already grounded in the source observation.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Point(NormPoint),
    Query(String),
    /// Identifier in the most recent compatible semantic snapshot.
    Node(u64),
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Point { .. } => "Target::Point",
            Self::Query { .. } => "Target::Query",
            Self::Node { .. } => "Target::Node",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotorGoal {
    Locate {
        query: Target,
    },
    Click {
        query: Target,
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
    Move {
        query: Target,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimedPointerState {
    /// Time since capture of the associated observation.
    pub offset: Duration,
    pub state: PointerState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroundingCandidate {
    pub label: String,
    pub point: NormPoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MotorEvent {
    Target {
        observation_id: u64,
        point: NormPoint,
        bounds: Option<Rect>,
    },
    Candidates {
        observation_id: u64,
        candidates: Vec<GroundingCandidate>,
    },
    Samples {
        observation_id: u64,
        timed_pointer_states: Vec<TimedPointerState>,
    },
    Finished {
        status: MotorStatus,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotorStatus {
    Completed,
    TargetNotFound,
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct Check {
    pub target_roi: Option<Rect>,
    pub before: Observation,
    pub after: Observation,
    pub expected_effect: String,
    pub stop_condition: Option<String>,
    pub predicate: Option<OsPredicate>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OsPredicate {
    FocusChanged,
    WindowTitleContains(String),
    /// Local comparison only. Clipboard contents stay out of the visual request.
    ClipboardMatches {
        expected_digest: u64,
        actual_digest: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Confirmed { reason: String },
    Contradicted { reason: String },
    Uncertain { reason: String },
}

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("Unsupported exchange operation: {0:?}")]
    Unsupported(LifecycleOperation),
    #[error("Invalid model configuration: {0}")]
    Config(String),
    #[error("{}", crate::ui_copy::ERR_MISSING_ENV.replacen("{}", .variable, 1).replacen("{}", .profile, 1))]
    MissingEnv { variable: String, profile: String },
    #[error("Model unavailable: {0}")]
    Unavailable(String),
    #[error("Model transport failed: {0}")]
    Transport(String),
    /// The status comes from the response head, never from a provider string.
    #[error("Model transport failed: {message}")]
    Http { status: u16, message: String },
    #[error("Model transport failed: {message}")]
    Io {
        os_error: i32,
        message: &'static str,
    },
    #[error("Invalid model response: {message}")]
    Rpc { code: i32, message: String },
    #[error("Invalid model response: {0}")]
    Protocol(String),
    #[error("Model deadline exceeded")]
    DeadlineExceeded,
    #[error("Model request cancelled")]
    Cancelled,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingConfig {
    pub routing: Routes,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileConfig>,
    /// Optional local pixel-change check in virtual desktop coordinates.
    pub verify_roi: Option<Rect>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routes {
    pub speech: String,
    pub brain: String,
    pub motor: String,
    pub verify: String,
}

/// Profiles name a credential source. Resolved key values stay in the adapter.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    pub cache: Option<crate::config::ProviderCacheConfig>,
    pub adapter: String,
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_store_false: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_confirmed_playback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<crate::models::LifecycleCapabilities>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_max_edge: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub speech_input: bool,
    pub brain_audio_input: bool,
    pub brain_audio_output: bool,
    pub brain_video: bool,
    pub continuous_motor: bool,
    pub visual_verification: bool,
}

#[derive(Clone)]
pub struct ModelBundle {
    pub speech: Arc<dyn Speech>,
    pub brain: Arc<dyn Brain>,
    pub decider: Arc<dyn Decider>,
    pub motor: Arc<dyn Motor>,
    pub verify: Arc<dyn Verify>,
    pub capabilities: ModelCapabilities,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_capabilities_cannot_authorize_replay_media_or_lifecycle() {
        let mut caps = InteractiveCapabilities {
            vision: true,
            ..Default::default()
        };
        assert!(!caps.image_ready(true, true));
        caps.image_prerequisite = Some(ImagePrerequisite::AudioSent);
        assert!(!caps.image_ready(false, true));
        assert!(caps.image_ready(true, false));
        caps.image_prerequisite = Some(ImagePrerequisite::AudioOrTextSent);
        assert!(caps.image_ready(false, true));
        assert!(
            caps.validate(true, false, PlaybackPrecision::Unknown)
                .is_err()
        );
        assert!(
            caps.validate(false, true, PlaybackPrecision::Estimated)
                .is_err()
        );
        assert!(
            caps.validate(false, false, PlaybackPrecision::Unknown)
                .is_ok()
        );
        let body = serde_json::json!({"store": false});
        assert!(brain::verify_client_replay(&body, true).is_ok());
        assert!(brain::verify_client_replay(&body, false).is_err());
        for body in [
            serde_json::json!({}),
            serde_json::json!({"store": true}),
            serde_json::json!({"store": false,"previous_response_id":"old"}),
        ] {
            assert!(brain::verify_client_replay(&body, true).is_err());
        }
        assert!(matches!(
            LifecycleCapabilities::default().require(LifecycleOperation::Drain),
            Err(ModelError::Unsupported(LifecycleOperation::Drain))
        ));
    }

    #[test]
    fn voice_gate_expires_and_playback_requires_the_rendered_key() {
        use wire::PlaybackReport;
        let now = Instant::now();
        assert_eq!(VoiceGateHint::default().state(now), VoiceGateState::Closed);
        let open = VoiceGateHint::received(true, now);
        assert_eq!(
            open.state(now + VoiceGateHint::RENEWAL),
            VoiceGateState::Open
        );
        assert_eq!(
            open.state(now + VoiceGateHint::MAX_AGE),
            VoiceGateState::Stale
        );
        assert!(!voice_output::eligible(true, true, "final"));
        let key = PlaybackKey {
            epoch: brain::history::EpochId(2),
            output_id: OutputId(8),
        };
        let mut position = crate::audio::PlaybackPosition {
            key,
            samples: 200,
            precision: PlaybackPrecision::Unknown,
        };
        let caps = InteractiveCapabilities {
            truncate: true,
            audio_output: true,
            ..Default::default()
        };
        let report =
            |p, interrupted| PlaybackReport::from_position(caps, key, Some(p), interrupted);
        assert_eq!(report(position, true), None);
        position.precision = PlaybackPrecision::Confirmed;
        assert_eq!(report(position, false), None);
        assert_eq!(
            report(position, true),
            Some(PlaybackReport::Truncate(position))
        );
        position.key.output_id = OutputId(9);
        assert_eq!(report(position, true), None);
    }

    #[test]
    fn routing_distinguishes_builtin_roles_and_named_profiles() {
        let config: RoutingConfig = toml::from_str(
            r#"
            [routing]
            speech = "disabled"
            brain = "gateway"
            motor = "direct"
            verify = "os"

            [profiles.gateway]
            adapter = "aggregate"
            endpoint = "https://router.example.com/v1"
            api_key_env = "DESKDIVE_ROUTER_KEY"
            "#,
        )
        .unwrap();

        let profile = &config.profiles[&config.routing.brain];
        assert_eq!(profile.adapter, "aggregate");
        assert_eq!(profile.api_key_env.as_deref(), Some("DESKDIVE_ROUTER_KEY"));
        assert_eq!(config.routing.motor, "direct");
    }

    #[test]
    fn profiles_reject_literal_keys() {
        let profile = "adapter = 'aggregate'\napi_key = 'literal'";
        assert!(toml::from_str::<ProfileConfig>(profile).is_err());
    }
}
