use super::{Action, ControlError, Duration, Reason, Target, Update, Work, gate};
use crate::control::ExecutionMode;
use crate::desktop::TextEntryEvidence;
use crate::models::{
    ModelError, RiskEscalation, RiskInput,
    motor::{is_explicit, is_explicit_query},
};

/// Points and pixel bounds refer to the frame the model saw. Descriptive
/// queries can be resolved against a fresh capture on the first turn.
pub(super) fn uses_frame_coordinates(update: &Update) -> bool {
    match update {
        Update::SceneDelta { changes, .. } => !changes.is_empty(),
        Update::SemanticAction { intent, target, .. }
            if intent.eq_ignore_ascii_case("click") || gate::destructive(intent) =>
        {
            let query = if target.trim().is_empty() {
                intent
            } else {
                target
            };
            is_explicit_query(query)
        }
        Update::Ready(action) => match action {
            Action::Click { target, .. }
            | Action::Move { target }
            | Action::Scroll { target, .. }
            | Action::Inspect {
                target: Some(target),
            } => is_explicit(target),
            Action::Drag { from, to } => is_explicit(from) || is_explicit(to),
            Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. } => true,
            Action::Inspect { target: None }
            | Action::Clear
            | Action::Stop
            | Action::Wait(_)
            | Action::Key { .. }
            | Action::Text(_) => false,
        },
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| uses_frame_coordinates(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

/// Final disposition of one step, including the repeat guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Allow,
    Plan(crate::control::ResolvedAction),
    Review { review_id: u64 },
    Block(Reason),
    RepeatBlocked,
}

pub(super) struct SafetyAdmission {
    pub review_id: u64,
    pub repeated: bool,
    pub visual_context: bool,
}

// A risk check needs fresh evidence without replacing a caller's observation.
async fn risk_capture(work: &mut Work) -> Result<super::Observation, ControlError> {
    let request = work.capture_request.clone();
    if work.last.is_some() {
        work.capture_raw(request, None).await
    } else {
        work.capture(request).await
    }
}

impl SafetyAdmission {
    pub async fn decide(
        &self,
        update: &Update,
        work: &mut Work,
    ) -> Result<AdmissionDecision, ControlError> {
        let nodes = update.node_ids().next().is_some();
        let mut base = self.safety(update, work, nodes).await?;
        let review = matches!(base, AdmissionDecision::Review { .. });
        if !matches!(
            base,
            AdmissionDecision::Allow | AdmissionDecision::Review { .. }
        ) || (review && !work.overlay.supports_confirmation() && work.entry.is_none())
        {
            return Ok(base);
        }
        let Some(attempt) = work.attempt.clone() else {
            return Ok(base);
        };
        // Unrestricted native trajectories resolve at their actual motor edge.
        // A configured policy must see the resolved proposal before review.
        if !nodes
            && work.policy.gate.settings == Default::default()
            && work.entry.is_none()
            && attempt.hold.is_none()
            && attempt.effect == super::Effect::DesktopInput
            && (review
                || matches!(update, Update::Ready(_))
                || matches!(update,Update::SemanticAction{intent,..} if intent.eq_ignore_ascii_case("focus_window")))
        {
            return Ok(base);
        }
        let frame = work.before().await?;
        let pin = work.resolve(update, &frame, frame.bounds).await?;
        if matches!(base, AdmissionDecision::Allow)
            && matches!(
                &pin.step,
                super::ResolvedStep::LaunchApp(id) if gate::shell(id) || gate::destructive(id)
            )
        {
            base = AdmissionDecision::Review {
                review_id: self.review_id,
            };
        }
        let decision = match work.evaluate(&frame, &pin).await {
            Ok(decision) => decision,
            Err(err) => {
                if let Some(code) = attempt.progress.lock().unwrap().refusal {
                    return Ok(AdmissionDecision::Block(code.label().into()));
                }
                return Err(err);
            }
        };
        let _ = attempt.resolved.set(pin);
        match decision.restrict(
            base,
            work.overlay
                .supports_confirmation()
                .then_some(self.review_id),
        ) {
            Ok(admission) => Ok(admission),
            Err(code) => {
                attempt.refuse(code);
                Ok(AdmissionDecision::Block(code.label().into()))
            }
        }
    }

    async fn safety(
        &self,
        update: &Update,
        work: &mut Work,
        nodes: bool,
    ) -> Result<AdmissionDecision, ControlError> {
        if matches!(update, Update::StillExport) {
            return Ok(if work.ctx.execution_mode == ExecutionMode::StepConfirm {
                AdmissionDecision::Review {
                    review_id: self.review_id,
                }
            } else {
                AdmissionDecision::Allow
            });
        }
        super::ControlValidation::update(update)?;
        let mode = work.ctx.execution_mode;
        if mode == ExecutionMode::Guide {
            return Ok(AdmissionDecision::Block(
                "Desktop input is disabled in Guide mode".into(),
            ));
        }
        let mut node_review = false;
        if nodes {
            let checked = if work.semantic.is_some() {
                let frame = work.capture(work.capture_request.clone()).await?;
                work.check_nodes(update, &frame).await
            } else {
                Err(super::RefusalCode::StaleContext)
            };
            match checked {
                Ok(review) => node_review = review,
                Err(code) => {
                    if let Some(attempt) = &work.attempt {
                        attempt.refuse(code);
                    }
                    return Ok(AdmissionDecision::Block(code.label().into()));
                }
            }
        }
        if mode == ExecutionMode::DryRun {
            let frame = work.before().await?;
            let action = match update {
                Update::Ready(Action::Wait(delay)) => super::ResolvedAction::wait(&frame, *delay),
                _ => work.resolve(update, &frame, frame.bounds).await?,
            };
            return Ok(AdmissionDecision::Plan(action));
        }
        if self.repeated {
            return Ok(AdmissionDecision::RepeatBlocked);
        }
        if gate::protected_entry(update) {
            work.entry = Some(work.wait(work.desktop.text_entry_evidence()).await?);
        }
        let entry = &work.entry;
        let floor = if node_review
            || mode == ExecutionMode::StepConfirm
            || matches!(
                entry,
                Some(TextEntryEvidence::UnknownFocus { .. } | TextEntryEvidence::Protected)
            )
            || (matches!(entry, Some(TextEntryEvidence::Unavailable))
                && work.policy.requires_clear())
        {
            true
        } else if gate::single_backspace(update) {
            !gate::editable(&work.capture(work.capture_request.clone()).await?)
        } else {
            gate::requires_review(update)
        };
        // A decider never receives an opportunity to waive the mandatory floor.
        if !floor {
            let (editable, frame) = match update {
                Update::Ready(Action::Text(_)) if mode == ExecutionMode::Standard => {
                    // Focus evidence is optional: unavailable capture stays None (fail-closed)
                    // instead of aborting before execution or post-action verification.
                    let editable = match risk_capture(work).await {
                        Ok(obs) => Some(gate::editable(&obs)),
                        Err(ControlError::Desktop(_)) => None,
                        Err(error) => return Err(error),
                    };
                    (editable, None)
                }
                Update::Ready(Action::Click {
                    target: Target::Node(_),
                    ..
                }) => (None, Some(work.before().await?.frame)),
                Update::Ready(Action::Click {
                    target: Target::Point(_),
                    ..
                }) if self.visual_context => (None, Some(risk_capture(work).await?.frame)),
                _ => (None, None),
            };
            let input = RiskInput {
                update: update.clone(),
                frame,
            };
            match work
                .decide(|decider, ctx| decider.risk_escalation_with_focus(ctx, input, editable))
                .await
            {
                Ok(RiskEscalation::Allow) => return Ok(AdmissionDecision::Allow),
                Ok(RiskEscalation::Review) | Err(ModelError::DeadlineExceeded) => {}
                Err(ModelError::Transport(_) | ModelError::Http { .. } | ModelError::Io { .. }) => {
                    tracing::warn!("risk_advice_unavailable");
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            work.decider_calls_saved += 1;
        }

        Ok(AdmissionDecision::Review {
            review_id: self.review_id,
        })
    }
}

impl super::ResolvedAction {
    pub(super) fn wait(frame: &super::Observation, delay: Duration) -> Self {
        Self {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step: super::ResolvedStep::Wait(delay),
        }
    }
}
