//! Commit facts at the Owner boundary. Context eviction and subscriber loss never own receipts.
use super::*;
use crate::context::TaskRecord;
use crate::desktop::{
    ObservationRef, ObservationStamp,
    index::{ObservationScope, Publication},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingReceipt {
    actuation: ActuationSettled,
    verification: VerificationDisposition,
}

impl PendingReceipt {
    fn needs_observation(&self) -> bool {
        use DispatchDisposition::*;
        use VerificationDisposition as V;
        matches!(
            (self.actuation.dispatch, self.verification),
            (Partial | Uncertain, _) | (Dispatched, V::Uncertain | V::Unavailable)
        )
    }
}

impl Owner {
    pub(super) fn emit(&mut self, fact: SessionFact) {
        self.stream.emit(self.authority.epoch(), fact);
    }

    pub(super) fn reference(&self, id: u64) -> Option<ObservationRef> {
        Some(ObservationRef {
            surface_id: self.binding.reference.surface_id,
            observation_id: id.try_into().ok()?,
        })
    }

    pub(super) fn scope(&self) -> ObservationScope<'_> {
        ObservationScope {
            instance_id: self.index.instance_id,
            session_id: &self.status.session_id,
            binding: self.binding.reference,
        }
    }

    pub(super) fn publish_observation(&mut self, frame: &Observation) {
        let Some(observation) = self.reference(frame.observation_id) else {
            return;
        };
        if self.index.lookup(self.scope(), observation).is_ok() {
            return;
        }
        if !self.monitors.is_empty() && self.monitors != frame.monitors {
            self.topology += 1;
            self.remote.semantic = None;
            let had_hint = self.remote.hint.is_some();
            self.retire_pointing();
            if had_hint {
                self.hint_repaint = Some(self.paint_pointing());
            }
        }
        self.monitors.clone_from(&frame.monitors);
        let scope = ObservationScope {
            instance_id: self.index.instance_id,
            session_id: &self.status.session_id,
            binding: self.binding.reference,
        };
        let stamp = ObservationStamp {
            observation,
            acquired_at: frame.captured_at,
            bounds: frame.bounds,
            raster: self
                .desktop
                .external()
                .and_then(|(_, adapter)| adapter.source_raster(frame.observation_id))
                .unwrap_or_else(|| frame.frame.dimensions()),
            topology_revision: self.topology,
            layout_revision: self
                .desktop
                .layout_revision(frame.observation_id)
                .unwrap_or(self.topology),
            source_revision: self.desktop.source_revision(frame.observation_id),
            scene_revision: self.status.scene_revision,
        };
        if self
            .index
            .publish(scope, Publication::Capture(stamp))
            .is_ok()
        {
            // Only a new foreground sample taken after both dispatch and
            // cleanup can establish the baseline for a new admission.
            if self.held.clear()
                && self.holding.is_none()
                && self
                    .reconcile_after
                    .is_some_and(|at| frame.captured_at >= at)
                && self.desktop.binding() == self.binding
            {
                // A new baseline supersedes outstanding evidence. It does not
                // revise the original dispatch or verification verdict.
                self.unresolved.retain(|r| !r.needs_observation());
                self.reconcile_after = None;
            }
            self.emit(SessionFact::ObservationPublished {
                observation,
                after_resume_of: None,
            });
        }
    }

    pub(super) fn interrupted(&mut self, kind: InterventionKind) {
        let prior_observation = self
            .local_observation_id()
            .and_then(|id| self.reference(id));
        self.emit(SessionFact::Intervention {
            kind,
            prior_observation,
            interrupted_origin: self.turn.as_ref().map(|t| t.origin.clone()),
        });
    }

    pub(super) fn open_attempt(&mut self, reply: &Destination, update: &Update) {
        let mut effect = effect(update);
        if !effect.requires_execution_authority()
            || self.config.execution_mode == ExecutionMode::DryRun
        {
            return;
        }
        if self.binding.kind != SurfaceKind::Native && effect.is_actuation() {
            effect = Effect::ExternalInput;
        }
        let step_index = self.block.as_ref().map_or(0, block::BlockRun::index);
        if step_index == 0 {
            self.next_proposal += 1;
        }
        let step = StepRef {
            origin: reply.origin.clone(),
            proposal_id: self.next_proposal,
            step_index,
        };
        let evidence = EvidenceRefs {
            proposed_from: if reply.local() {
                self.local_observation_id()
            } else {
                self.status.observation_id
            }
            .and_then(|id| self.reference(id)),
            ..Default::default()
        };
        let mut deadline = self.turn.as_ref().unwrap().deadline;
        if let Some(expiry) = self.authority.expires_at() {
            deadline = deadline.min(expiry.into());
        }
        let mut attempt = Attempt::new(step.clone(), effect, evidence, deadline);
        // Keep the same tree through review, even if another client reads a snapshot.
        if update.node_ids().next().is_some() {
            attempt.semantic = self
                .remote
                .semantic
                .as_ref()
                .filter(|binding| {
                    !reply.external
                        || self
                            .remote
                            .inflight
                            .as_ref()
                            .is_some_and(|m| m.client == binding.source.client)
                })
                .cloned();
        }
        if reply.external
            && let Some(mutation) = &self.remote.inflight
        {
            attempt.hold.clone_from(&mutation.hold);
            self.remote.registry.settle(
                mutation.client,
                mutation.id,
                crate::host::RequestState::InFlight(step.clone()),
            );
        }
        let sensitive = gate::protected_entry(update) || update.node_ids().next().is_some();
        attempt.progress.get_mut().unwrap().defer_proposal = sensitive;
        self.remote.policy_reason = None;
        self.attempt = Some(Arc::new(attempt));
        self.context.record_task(TaskRecord {
            evidence,
            ..TaskRecord::new(step.clone(), effect)
        });
        if !sensitive {
            self.emit(SessionFact::ActionProposed {
                step,
                effect,
                evidence,
            });
        }
    }

    pub(super) fn record_policy(&mut self) {
        let Some(a) = self.attempt.clone() else {
            return;
        };
        let (decision, refusal, proposed, evidence) = {
            let mut p = a.progress.lock().unwrap();
            (
                p.decision.take(),
                p.refusal,
                std::mem::take(&mut p.defer_proposal),
                p.evidence,
            )
        };
        let protected = refusal == Some(RefusalCode::ProtectedEntry)
            || decision == Some(PolicyDecision::Deny(PolicyReason::ProtectedEntry));
        if protected || decision.is_some() {
            self.protected_input = protected;
            self.stream.set_protected_input(protected);
        }
        if proposed && decision.is_some() {
            self.emit(SessionFact::ActionProposed {
                step: a.step.clone(),
                effect: a.effect,
                evidence,
            });
        }
        if let Some(decision) = decision {
            self.remote.policy_reason = match decision {
                PolicyDecision::Pass => None,
                PolicyDecision::Deny(reason) => Some(PolicyRestriction::Deny(reason)),
                PolicyDecision::RequireReview { source, reason } => {
                    Some(PolicyRestriction::RequireReview { source, reason })
                }
            };
            self.emit(SessionFact::PolicyEvaluated {
                step: a.step.clone(),
                decision,
                policy_revision: self.policy.gate.revision,
            });
        }
    }

    pub(super) fn review_fact(&mut self, review_id: u64, disposition: ReviewDisposition) {
        if let Some(a) = &self.attempt {
            let progress = a.progress.lock().unwrap();
            if progress.refusal == Some(RefusalCode::ProtectedEntry) {
                self.protected_input = true;
                self.stream.set_protected_input(true);
            }
            let evidence = progress.evidence;
            drop(progress);
            self.emit(SessionFact::ReviewSettled {
                step: a.step.clone(),
                review_id,
                disposition,
                evidence,
            });
        }
    }

    pub(super) fn released(&mut self, ok: bool) {
        let held = if ok {
            HeldInputs::default()
        } else {
            self.desktop
                .held_inputs()
                .filter(|h| !h.clear())
                .unwrap_or_else(|| {
                    let mut held = self.held.clone();
                    held.state = if held.clear() {
                        HeldInputState::Unknown
                    } else {
                        HeldInputState::ReleasePending
                    };
                    held
                })
        };
        self.input_state(held);
    }

    pub(super) fn input_state(&mut self, held: HeldInputs) {
        if self.held != held {
            self.held = held;
            if let Some(step) = self
                .held_step
                .clone()
                .or_else(|| self.attempt.as_ref().map(|a| a.step.clone()))
            {
                if self.held.clear() {
                    // Reconcile only this step's outstanding release. The original
                    // ActuationSettled event remains an immutable historical fact.
                    self.unresolved
                        .retain(|r| r.actuation.step != step || r.needs_observation());
                    if self.reconcile_after.is_some() {
                        self.reconcile_after = Some(Instant::now());
                    }
                }
                self.emit(SessionFact::input_state_changed(step.clone(), &self.held));
                self.held_step = (!self.held.clear()).then_some(step);
            }
        }
    }

    pub(super) fn settle_attempt(&mut self, result: &Result<ResultMsg, ControlError>) {
        use VerificationDisposition as V;
        let Some(a) = self.attempt.take() else { return };
        let p = a.progress.lock().unwrap();
        self.holding = (*a.phase.lock().unwrap() == HoldState::ReleasePending).then(|| a.clone());
        let mut evidence = p.evidence;
        let verification = match result {
            Ok(ResultMsg::Verified(ev)) => {
                evidence.observed_after = self.reference(ev.observation_id);
                match ev.verdict {
                    Verdict::Confirmed { .. } => V::Confirmed,
                    Verdict::Contradicted { .. } => V::Contradicted,
                    Verdict::Uncertain { .. } => V::Uncertain,
                }
            }
            Ok(ResultMsg::AppliedUnverified { .. }) => V::Unavailable,
            _ => V::NotRequested,
        };
        if p.held.as_ref().is_some_and(|h| !h.clear()) || !self.held.clear() {
            self.held_step = Some(a.step.clone());
        }
        if let Some(held) = &p.held {
            self.input_state(held.clone());
        } else if let Some(held) = self.desktop.held_inputs().filter(|held| !held.clear()) {
            self.input_state(held);
        }
        let refusal = p.refusal.or(match result {
            Ok(ResultMsg::Failed(s)) if s == crate::ui_copy::ERR_REVIEW_UNAVAILABLE => {
                Some(RefusalCode::ConfirmationUnavailable)
            }
            Err(ControlError::ReviewRejected(_)) => Some(RefusalCode::StaleTarget),
            _ => None,
        });
        if let Some(mutation) = &mut self.remote.inflight {
            mutation.refusal = refusal;
        }
        let step = a.step.clone();
        let receipt = ActuationSettled {
            step: step.clone(),
            effect: a.effect,
            evidence: EvidenceRefs {
                observed_after: None,
                ..evidence
            },
            dispatch: p.dispatch,
            adapter_received: p.received,
            application: p.application,
            held_inputs: self.held.clone(),
        };
        self.context.record_task(TaskRecord {
            step: step.clone(),
            effect: a.effect,
            dispatch: Some(receipt.dispatch),
            verification: Some(verification),
            evidence,
            refusal,
        });
        self.emit(SessionFact::actuation(&receipt, refusal));
        if receipt.dispatch != DispatchDisposition::NotDispatched {
            self.emit(SessionFact::VerificationSettled {
                step,
                disposition: verification,
                evidence,
            });
        }
        let pending = PendingReceipt {
            actuation: receipt,
            verification,
        };
        let needs_observation = pending.needs_observation();
        if needs_observation {
            self.reconcile_after = Some(Instant::now());
        }
        if needs_observation || !pending.actuation.held_inputs.clear() {
            self.unresolved.push(pending);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{MemoryRevision, MemorySnapshot},
        models::routing::{RoutingConfig, build_models},
        session_events::SessionEventStream,
    };

    fn test_owner() -> Owner {
        let mut cfg = ControlConfig::default();
        cfg.session_events.enabled = true;
        Owner::new(
            cfg,
            Arc::new(crate::desktop::FakeDesktop::new()),
            Arc::new(crate::overlay::FakeOverlay::new()),
            None,
            build_models(&RoutingConfig::default()).unwrap(),
            ControlRuntime::default(),
        )
    }

    #[tokio::test]
    async fn only_an_ungrounded_brain_can_recover_without_an_eligible_frame() {
        let mut owner = test_owner();
        let envelope = Envelope {
            session_id: owner.status.session_id.clone(),
            generation_id: owner.status.generation_id,
            scene_revision: owner.status.scene_revision,
            seq: 1,
            command_id: "private".into(),
            observation_id: Some(7),
        };
        for action in [
            Action::Inspect { target: None },
            Action::Wait(Duration::from_millis(1)),
        ] {
            let update = Update::Ready(action);
            assert!(owner.reject(&envelope, &update, true).is_none());
            assert!(owner.reject(&envelope, &update, false).is_some());
            owner.status.observation_id = Some(8);
            assert!(owner.reject(&envelope, &update, true).is_some());
            owner.status.observation_id = None;
        }
        let target = Target::Query("private".into());
        assert!(
            owner
                .reject(
                    &envelope,
                    &Update::Ready(Action::Inspect {
                        target: Some(target.clone())
                    }),
                    true
                )
                .is_some()
        );
        assert!(
            owner
                .reject(&envelope, &Update::Ready(Action::Move { target }), true)
                .is_some()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fresh_observation_retires_unverified_dispatch_without_changing_its_verdict() {
        use VerificationDisposition as V;
        let mut owner = test_owner();
        owner.begin_turn();
        let reader = owner.stream.reader();
        for disposition in [V::Unavailable, V::Uncertain] {
            let before = owner.desktop.observe(Default::default()).await.unwrap();
            let id = before.observation_id;
            owner.open_attempt(
                &Destination::new(owner.proposal_origin()),
                &Update::Ready(Action::Key {
                    chord: vec!["F2".into()],
                }),
            );
            let attempt = owner.attempt.as_ref().unwrap();
            let step = attempt.step.clone();
            attempt.mark(id, DispatchDisposition::Dispatched);
            tokio::time::advance(Duration::from_millis(1)).await;
            let result = if disposition == V::Unavailable {
                attempt.progress.lock().unwrap().held = Some(HeldInputs {
                    state: HeldInputState::ReleasePending,
                    ..Default::default()
                });
                ResultMsg::AppliedUnverified {
                    receipt: Receipt {
                        observation_id: id,
                        started_at: before.captured_at,
                        completed_at: Instant::now(),
                    },
                    reason: "capture failed".into(),
                }
            } else {
                ResultMsg::Verified(Evidence {
                    observation_id: id,
                    verdict: Verdict::Uncertain {
                        reason: "unclear".into(),
                    },
                    elapsed: Duration::ZERO,
                })
            };
            owner.settle_attempt(&Ok(result));
            owner.released(true);
            owner.publish_observation(&before);
            assert_eq!(owner.unresolved.len(), 1);
            assert_eq!(owner.unresolved[0].verification, disposition);
            let fresh = owner.desktop.observe(Default::default()).await.unwrap();
            owner.publish_observation(&fresh);
            assert!(owner.unresolved.is_empty());
            assert_eq!(
                owner.context.tasks.last().unwrap().verification,
                Some(disposition)
            );
            let verdicts = reader
                .read_after(0)
                .into_iter()
                .filter_map(|event| match event.fact {
                    SessionFact::VerificationSettled {
                        step: settled,
                        disposition,
                        ..
                    } if settled == step => Some(disposition),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(verdicts, [disposition]);
        }
    }

    #[tokio::test]
    async fn confirmed_release_reconciles_only_its_step_and_preserves_published_receipt() {
        let mut owner = test_owner();
        owner.begin_turn();
        let reader = owner.stream.reader();
        for dispatch in [
            DispatchDisposition::Uncertain,
            DispatchDisposition::Partial,
            DispatchDisposition::NotDispatched,
        ] {
            owner.open_attempt(
                &Destination::new(owner.proposal_origin()),
                &Update::Ready(Action::Key {
                    chord: vec!["F2".into()],
                }),
            );
            let a = owner.attempt.as_ref().unwrap();
            a.mark(1, dispatch);
            if dispatch != DispatchDisposition::Uncertain {
                a.progress.lock().unwrap().held = Some(HeldInputs {
                    state: HeldInputState::ReleasePending,
                    ..Default::default()
                });
            }
            owner.settle_attempt(&Err(DesktopError::Cancelled.into()));
            if dispatch == DispatchDisposition::Partial {
                let original = owner.unresolved.clone();
                owner.released(true);
                assert_eq!(owner.unresolved, original);
            }
        }
        assert_eq!(owner.unresolved.len(), 3);
        let pending = owner.unresolved[2].actuation.step.clone();
        owner.released(true);
        assert_eq!(owner.unresolved.len(), 2);
        assert!(
            owner
                .unresolved
                .iter()
                .all(PendingReceipt::needs_observation)
        );
        let fresh = owner.desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&fresh);
        assert!(owner.unresolved.is_empty());
        let events = reader.read_after(0);
        assert!(events.iter().any(|ev|matches!(&ev.fact,SessionFact::ActuationSettled{step,held_inputs,..} if step==&pending && held_inputs.state==HeldInputState::ReleasePending)));
        assert!(events.iter().any(|ev|matches!(&ev.fact,SessionFact::InputStateChanged{step,held_inputs} if step==&pending && held_inputs.state==HeldInputState::Known)));
    }

    #[tokio::test]
    async fn m1_receipt_survives_eviction_and_replacement_while_late_commit_folds_once() {
        for enabled in [true, false] {
            let mut cfg = ControlConfig::default();
            cfg.session_events.enabled = enabled;
            cfg.policy.require_verified_non_protected_entry = true;
            let mut owner = Owner::new(
                cfg,
                Arc::new(crate::desktop::FakeDesktop::new()),
                Arc::new(crate::overlay::FakeOverlay::new()),
                None,
                build_models(&RoutingConfig::default()).unwrap(),
                ControlRuntime::default(),
            );
            let reader = owner.stream.reader();
            let provisional = owner.provisional_origin();
            assert_eq!(owner.turn_id, 0);
            owner.begin_turn();
            let origin = owner.proposal_origin();
            assert_eq!(origin.generation_id, provisional.generation_id);
            assert!(!owner.authority.permits(&ProposalOrigin {
                turn_id: origin.turn_id + 1,
                ..origin.clone()
            }));
            owner.open_attempt(
                &Destination::new(origin.clone()),
                &Update::Ready(Action::Text("secret".into())),
            );
            let a = owner.attempt.clone().unwrap();
            let mut work = owner.work();
            work.entry = Some(work.desktop.text_entry_evidence().await.unwrap());
            let frame = work.before().await.unwrap();
            let pin = ResolvedAction {
                observation_id: frame.observation_id,
                bounds: frame.bounds,
                step: ResolvedStep::Text("secret".into()),
            };
            work.evaluate(&frame, &pin).await.unwrap();
            a.mark(frame.observation_id, DispatchDisposition::Partial);
            owner.settle_attempt(&Err(DesktopError::Cancelled.into()));
            let original = owner.unresolved[0].clone();
            assert_eq!(
                original.actuation.evidence.dispatched_against,
                owner.reference(frame.observation_id)
            );
            for id in 2..=66 {
                owner.context.record_task(TaskRecord::new(
                    StepRef {
                        proposal_id: id,
                        ..a.step.clone()
                    },
                    a.effect,
                ));
            }
            assert!(owner.context.tasks.iter().all(|t| t.step != a.step));
            owner.context.begin_flush();
            owner
                .apply_memory_snapshot(MemorySnapshot {
                    profile: Default::default(),
                    revision: MemoryRevision(2),
                    text: "durable".into(),
                })
                .unwrap();
            owner.context.set_objective(owner.turn_id, "late request");
            owner.turn.as_mut().unwrap().answer = "late reply".into();
            owner.finish_command();
            owner.context.finish_flush("replacement");
            owner.context.finish_flush("duplicate");
            assert_eq!(
                owner.context.conversation.summary(),
                "replacement\nuser: late request — assistant: late reply"
            );
            assert!(owner.context.objective.is_none());
            assert_eq!(owner.context.memory.as_ref().unwrap().text, "durable");
            owner.context.reset();
            let events = reader.read_after(0);
            assert_eq!(
                events.iter().any(|e| matches!(
                    e.fact,
                    SessionFact::ActuationSettled {
                        dispatch: DispatchDisposition::Partial,
                        ..
                    }
                )),
                enabled
            );
            assert_eq!(owner.unresolved, [original]);
            owner.begin_turn();
            assert!(!owner.permits(&origin));
            assert!(owner.proposal_origin().turn_id > origin.turn_id);
        }
    }
}
