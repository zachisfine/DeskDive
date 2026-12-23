//! Optional structural projection. No raster, command, key identity or free-form reason.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    control::{
        CommandOutcome, DispatchDisposition, Effect, EvidenceRefs, ExecutionEpoch, HeldInputState,
        InterventionKind, PauseId, PolicyDecision, ProposalOrigin, RefusalCode, ReviewRejection,
        StepRef, VerificationDisposition,
    },
    decimal,
    desktop::{ObservationRef, ViewId},
    models::{ExchangeRef, FrameDelivery},
    surface::{ApplicationDisposition, SurfaceBindingRef},
};

pub mod local;
pub mod projection;

pub use local::{EventReader, LocalSessionEvents};

pub const SCHEMA: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventStamp {
    pub schema: u8,
    pub instance_id: Uuid,
    #[serde(with = "decimal")]
    pub sequence: u64,
    #[serde(with = "decimal")]
    pub mono_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEvent {
    pub stamp: EventStamp,
    pub session_id: String,
    pub fact: SessionFact,
}

/// A cursor starts at zero. A gap's sequence is its last missing record,
/// so callers always advance to the last returned stamp, including gaps.
pub trait SessionEventStream {
    fn read_after(&self, sequence: u64) -> Vec<SessionEvent>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldInputCounts {
    pub state: HeldInputState,
    pub keys: u32,
    pub buttons: u32,
    pub modifiers: u32,
    pub unresolved: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDisposition {
    Accepted,
    Rejected(ReviewRejection),
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapFact {
    #[serde(with = "decimal")]
    pub first_missing: u64,
    #[serde(with = "decimal")]
    pub last_missing: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionFact {
    TurnOpened {
        origin: ProposalOrigin,
        binding: SurfaceBindingRef,
    },
    ObservationPublished {
        observation: ObservationRef,
        after_resume_of: Option<PauseId>,
    },
    ViewDelivered {
        view_id: ViewId,
        delivery: FrameDelivery,
    },
    ActionProposed {
        step: StepRef,
        effect: Effect,
        evidence: EvidenceRefs,
    },
    PolicyEvaluated {
        step: StepRef,
        decision: PolicyDecision,
        #[serde(with = "decimal")]
        policy_revision: u64,
    },
    ReviewSettled {
        step: StepRef,
        #[serde(with = "decimal")]
        review_id: u64,
        disposition: ReviewDisposition,
        evidence: EvidenceRefs,
    },
    ActuationSettled {
        step: StepRef,
        dispatch: DispatchDisposition,
        adapter_received: Option<bool>,
        application: Option<ApplicationDisposition>,
        held_inputs: HeldInputCounts,
        evidence: EvidenceRefs,
        reason: Option<RefusalCode>,
    },
    VerificationSettled {
        step: StepRef,
        disposition: VerificationDisposition,
        evidence: EvidenceRefs,
    },
    InputStateChanged {
        step: StepRef,
        held_inputs: HeldInputCounts,
    },
    Intervention {
        kind: InterventionKind,
        interrupted_origin: Option<ProposalOrigin>,
        prior_observation: Option<ObservationRef>,
    },
    SessionResumed {
        pause_id: PauseId,
        resume_observation: Option<ObservationRef>,
    },
    AuthorityRevoked {
        #[serde(with = "crate::control::EpochRef")]
        epoch: ExecutionEpoch,
    },
    ExchangeBound {
        origin: ProposalOrigin,
        exchange: ExchangeRef,
    },
    TurnClosed {
        origin: ProposalOrigin,
        outcome: CommandOutcome,
    },
    Gap(GapFact),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_ids_are_decimal_in_json_and_numeric_in_messagepack() {
        let event = SessionEvent {
            stamp: EventStamp {
                schema: SCHEMA,
                instance_id: Uuid::nil(),
                sequence: u64::MAX,
                mono_us: 77,
            },
            session_id: "session".into(),
            fact: SessionFact::ObservationPublished {
                observation: ObservationRef {
                    surface_id: 3,
                    observation_id: u64::MAX.try_into().unwrap(),
                },
                after_resume_of: Some(PauseId(13)),
            },
        };
        let mut json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["stamp"]["sequence"], u64::MAX.to_string());
        let published = &json["fact"]["observation_published"];
        assert_eq!(
            published["observation"]["observation_id"],
            u64::MAX.to_string()
        );
        assert_eq!(published["after_resume_of"], "13");
        assert_eq!(
            serde_json::from_value::<SessionEvent>(json.clone()).unwrap(),
            event
        );
        json["fact"]["observation_published"]["observation"]["observation_id"] = "0".into();
        assert!(serde_json::from_value::<SessionEvent>(json).is_err());
        let bytes = rmp_serde::to_vec_named(&event).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<SessionEvent>(&bytes).unwrap(),
            event
        );
        assert_eq!(rmp_serde::to_vec(&PauseId(13)).unwrap(), [13]);
        assert_eq!(serde_json::to_string(&ExecutionEpoch(13)).unwrap(), "13");
    }
}
