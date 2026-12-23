//! Privacy-bounded projection of Owner facts for local subscribers.
use super::*;
use crate::{
    control::{ActuationSettled, HeldInputs, PolicyReason},
    desktop::EntryState,
    models::FrameView,
};

impl From<&HeldInputs> for HeldInputCounts {
    fn from(held: &HeldInputs) -> Self {
        let count = |n| u32::try_from(n).unwrap_or(u32::MAX);
        Self {
            state: held.state,
            keys: count(held.keys.len()),
            buttons: count(held.buttons.len()),
            modifiers: count(held.modifiers.len()),
            unresolved: count(held.unresolved.len()),
        }
    }
}

impl SessionFact {
    pub fn actuation(receipt: &ActuationSettled, reason: Option<RefusalCode>) -> Self {
        Self::ActuationSettled {
            step: receipt.step.clone(),
            dispatch: receipt.dispatch,
            adapter_received: receipt.adapter_received,
            application: receipt.application,
            held_inputs: (&receipt.held_inputs).into(),
            evidence: receipt.evidence,
            reason,
        }
    }

    pub fn input_state_changed(step: StepRef, held: &HeldInputs) -> Self {
        Self::InputStateChanged {
            step,
            held_inputs: held.into(),
        }
    }

    /// The only strings in a fact are Owner-issued session IDs. Check both
    /// origins on supersession, and account for the actual retained allocations.
    pub(super) fn origins(&self) -> impl Iterator<Item = &ProposalOrigin> {
        use SessionFact::*;
        let (first, second) = match self {
            TurnOpened { origin, .. }
            | ExchangeBound { origin, .. }
            | TurnClosed { origin, .. } => (Some(origin), None),
            ActionProposed { step, .. }
            | PolicyEvaluated { step, .. }
            | ReviewSettled { step, .. }
            | ActuationSettled { step, .. }
            | VerificationSettled { step, .. }
            | InputStateChanged { step, .. } => (Some(&step.origin), None),
            Intervention {
                kind,
                interrupted_origin,
                ..
            } => {
                let retired = match kind {
                    InterventionKind::Paused { .. } => None,
                    InterventionKind::Superseded { retired_origin, .. } => Some(retired_origin),
                };
                (interrupted_origin.as_ref(), retired)
            }
            ObservationPublished { .. }
            | ViewDelivered { .. }
            | SessionResumed { .. }
            | AuthorityRevoked { .. }
            | Gap(_) => (None, None),
        };
        first.into_iter().chain(second)
    }

    pub(super) fn permitted(&self, protected: bool) -> bool {
        use SessionFact::*;
        match self {
            TurnOpened { .. }
            | TurnClosed { .. }
            | ExchangeBound { .. }
            | Intervention { .. }
            | SessionResumed { .. }
            | AuthorityRevoked { .. } => true,
            // Gaps are produced by the cursor from actual loss.
            Gap(_) => false,
            _ if protected => false,
            PolicyEvaluated {
                decision: PolicyDecision::Deny(PolicyReason::ProtectedEntry),
                ..
            }
            | ActuationSettled {
                reason: Some(RefusalCode::ProtectedEntry),
                ..
            } => false,
            ActionProposed { evidence, .. }
            | ReviewSettled { evidence, .. }
            | ActuationSettled { evidence, .. }
            | VerificationSettled { evidence, .. } => !evidence
                .entry
                .is_some_and(|e| e.state == EntryState::Protected),
            ViewDelivered { delivery, .. } => delivery.view != FrameView::Decorated,
            ObservationPublished { .. } | PolicyEvaluated { .. } | InputStateChanged { .. } => true,
        }
    }
}

/// Tracks a pause in the post-revocation epoch. Exchange reconnects have no
/// bearing on this association. Only the Owner can report an explicit Resume.
pub(super) struct PauseBracket {
    epoch: ExecutionEpoch,
    id: PauseId,
    prior: Option<ObservationRef>,
    resumed: bool,
    opened: u64,
}

impl PauseBracket {
    pub(super) fn resume(&mut self, epoch: ExecutionEpoch, id: PauseId) -> bool {
        if self.epoch != epoch || self.id != id || self.resumed {
            return false;
        }
        self.resumed = true;
        true
    }

    pub(super) fn project(
        open: &mut Option<Self>,
        epoch: ExecutionEpoch,
        sequence: u64,
        evicted: u64,
        fact: &mut SessionFact,
    ) {
        if open
            .as_ref()
            .is_some_and(|p| p.epoch != epoch || p.opened <= evicted)
        {
            *open = None;
        }
        match fact {
            SessionFact::Intervention {
                kind,
                prior_observation,
                ..
            } => {
                *open = match kind {
                    InterventionKind::Paused { pause_id, .. } => Some(Self {
                        epoch,
                        id: *pause_id,
                        prior: *prior_observation,
                        resumed: false,
                        opened: sequence,
                    }),
                    InterventionKind::Superseded { .. } => None,
                };
            }
            SessionFact::ObservationPublished {
                observation,
                after_resume_of,
            } => {
                *after_resume_of = None;
                if let Some(pause) = open
                    && pause.resumed
                    && pause.prior.is_none_or(|prior| {
                        prior.surface_id == observation.surface_id
                            && prior.observation_id < observation.observation_id
                    })
                {
                    *after_resume_of = Some(pause.id);
                    *open = None;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::SessionEventSettings,
        control::{HeldInput, Modifier},
        desktop::MouseButton,
    };

    #[test]
    fn settlement_and_async_release_expose_only_counts_and_uncertainty() {
        let mut events = LocalSessionEvents::new(
            &SessionEventSettings { enabled: true },
            Uuid::nil(),
            "s".into(),
        );
        let epoch = ExecutionEpoch(8);
        let mut receipt = ActuationSettled {
            step: StepRef {
                origin: ProposalOrigin {
                    session_id: "s".into(),
                    epoch,
                    generation_id: 1,
                    turn_id: u64::MAX,
                },
                proposal_id: u64::MAX,
                step_index: 2,
            },
            effect: Effect::ExternalInput,
            evidence: EvidenceRefs::default(),
            dispatch: DispatchDisposition::Partial,
            adapter_received: Some(true),
            application: Some(ApplicationDisposition::Unknown),
            held_inputs: HeldInputs {
                state: HeldInputState::ReleasePending,
                keys: vec!["secret".into()],
                buttons: vec![MouseButton::Right],
                modifiers: vec![Modifier::Control],
                unresolved: vec![HeldInput::Key("secret".into())],
            },
        };
        let settled = SessionFact::actuation(&receipt, None);
        events.set_protected_input(true);
        events.emit(epoch, settled.clone());
        events.emit(
            epoch,
            SessionFact::input_state_changed(receipt.step.clone(), &receipt.held_inputs),
        );
        events.set_protected_input(false);
        events.emit(
            epoch,
            SessionFact::actuation(&receipt, Some(RefusalCode::ProtectedEntry)),
        );
        events.emit(epoch, settled);
        receipt.held_inputs.state = HeldInputState::Known;
        receipt.held_inputs.unresolved.clear();
        events.emit(
            epoch,
            SessionFact::input_state_changed(receipt.step, &receipt.held_inputs),
        );
        let batch = events.reader().read_after(0);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].stamp.sequence, 1);
        let json = serde_json::to_value(&batch).unwrap();
        let first = &json[0]["fact"]["actuation_settled"];
        assert_eq!(first["step"]["origin"]["turn_id"], u64::MAX.to_string());
        assert_eq!(first["step"]["proposal_id"], u64::MAX.to_string());
        assert_eq!(
            first["held_inputs"],
            serde_json::json!({
                "state":"release_pending","keys":1,"buttons":1,"modifiers":1,"unresolved":1,
            })
        );
        assert_eq!(
            json[1]["fact"]["input_state_changed"]["held_inputs"]["unresolved"],
            0
        );
        assert!(!json.to_string().contains("secret"));
    }
}
