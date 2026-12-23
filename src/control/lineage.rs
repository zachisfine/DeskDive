use serde::{Deserialize, Serialize};

use super::{Effect, HeldInputs, ProposalOrigin};
use crate::{
    decimal,
    desktop::{EntryReason, EntrySource, EntryState, ObservationRef},
    surface::{ApplicationDisposition, SurfaceBindingRef},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StepRef {
    pub origin: ProposalOrigin,
    #[serde(with = "decimal")]
    pub proposal_id: u64,
    pub step_index: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRefs {
    pub proposed_from: Option<ObservationRef>,
    pub reviewed: Option<ObservationRef>,
    pub rechecked: Option<ObservationRef>,
    pub dispatched_against: Option<ObservationRef>,
    pub observed_after: Option<ObservationRef>,
    pub entry: Option<EntryEvidenceRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryEvidenceRef {
    #[serde(with = "decimal")]
    pub sampled_mono_us: u64,
    pub source: EntrySource,
    pub state: EntryState,
    pub reason: Option<EntryReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchDisposition {
    NotDispatched,
    AlreadySatisfied,
    Dispatched,
    Partial,
    Uncertain,
}

/// Transport acceptance, application and later verification are independent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActuationSettled {
    pub step: StepRef,
    pub effect: Effect,
    pub evidence: EvidenceRefs,
    pub dispatch: DispatchDisposition,
    pub adapter_received: Option<bool>,
    pub application: Option<ApplicationDisposition>,
    pub held_inputs: HeldInputs,
}

/// The local verifier's free-form explanation is private to its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationDisposition {
    NotRequested,
    Confirmed,
    Contradicted,
    Uncertain,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PauseId(#[serde(with = "decimal")] pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterventionKind {
    Paused {
        pause_id: PauseId,
        origin: InterventionOrigin,
    },
    Superseded {
        reason: SupersessionReason,
        retired_origin: ProposalOrigin,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterventionOrigin {
    PhysicalTakeover,
    ExternalInjected,
    Operator,
    Companion,
    MonitorLost,
    ExternalOperator {
        binding: SurfaceBindingRef,
        #[serde(with = "decimal")]
        report_id: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupersessionReason {
    CommittedRedirect,
    SceneInvalidated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    ConfirmationUnavailable,
    InputUnavailable,
    InterventionUnavailable,
    ProtectedEntry,
    EntryEvidenceRequired,
    StaleTarget,
    StaleContext,
    ObservationExpired,
    StreamStalled,
    PreflightUnavailable,
    PolicyDenied,
    PolicyUnavailable,
    SurfaceRevoked,
    AdapterUnavailable,
    HelperContainmentUnavailable,
    IdempotencyConflict,
    ResultUnavailable,
    FrameDeliveryUnavailable,
    FrameDeliveryTimeout,
}
