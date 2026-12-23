use crate::overlay::ReviewPrompt;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewOrigin {
    PhysicalHud,
    PhysicalShortcut,
}

/// Evidence for one presentation of a review. Only control can mint it after
/// checking physical HUD activation or an exclusively consumed shortcut.
///
/// ```compile_fail
/// use deskdive::control::{ReviewApproval, ReviewOrigin};
/// let _ = ReviewApproval {
///     review_id: 1,
///     presentation_id: 2,
///     origin: ReviewOrigin::PhysicalHud,
/// };
/// ```
pub struct ReviewApproval {
    review_id: u64,
    presentation_id: u64,
    origin: ReviewOrigin,
    proposal: ProposalOrigin,
    pub(super) still_source: Option<Box<Observation>>,
}

impl ReviewApproval {
    pub fn review_id(&self) -> u64 {
        self.review_id
    }

    pub fn presentation_id(&self) -> u64 {
        self.presentation_id
    }

    pub fn origin(&self) -> ReviewOrigin {
        self.origin
    }
}

pub(super) struct Pending {
    pub prompt: ReviewPrompt,
    pub update: Update,
    pub(super) pin: Option<ResolvedAction>,
    entry: Option<TextEntryEvidence>,
    pub(super) entry_watch: Option<BoxFuture<'static, ReviewRejection>>,
    origin: ProposalOrigin,
    tool: Option<String>,
    external: bool,
    exchange: Option<ExchangeRef>,
    pub(super) grant: Option<GrantLease>,
    options: SubmitOptions,
    pub(super) withdrawn: bool,
    /// Reserved for the interval between physical acceptance and dispatch.
    rechecking: bool,
}

impl Pending {
    pub(super) fn rechecking(&self) -> bool {
        self.rechecking
    }

    pub(super) fn withdraw(&mut self, id: Option<&str>) -> bool {
        // A model may withdraw its own proposal. The prompt belongs to the user.
        if let Some(tool) = &self.tool
            && id.is_none_or(|id| id == tool)
        {
            self.withdrawn = true;
            return true;
        }
        false
    }

    pub(super) fn matches_withdrawal(&self, tool: &ToolCall) -> bool {
        self.origin == tool.origin
            && self.exchange == tool.exchange
            && self.tool.as_ref() == Some(&tool.command_id)
    }
}

async fn check_entry(
    desktop: &dyn DesktopBackend,
    original: &TextEntryEvidence,
    policy: &Policy,
    attempt: &Attempt,
) -> Result<(), ReviewRejection> {
    TextEntryEvidence::with_probe(async {
        let live = desktop
            .text_entry_evidence()
            .await
            .map_err(|_| ReviewRejection::EntryBlocked)?;
        policy.check_entry(attempt, &live, original)
    })
    .await
}

impl Work {
    async fn recheck_entry(
        &self,
        original: Option<&TextEntryEvidence>,
    ) -> Result<(), ControlError> {
        let Some(original) = original else {
            return Ok(());
        };
        self.wait(async {
            check_entry(
                self.desktop.as_ref(),
                original,
                &self.policy,
                self.attempt.as_ref().unwrap(),
            )
            .await
            .map_err(ControlError::ReviewRejected)
        })
        .await
    }
}

impl Owner {
    pub(super) fn propose(
        &mut self,
        update: Update,
        mut reply: Destination,
        review_id: u64,
        entry: Option<TextEntryEvidence>,
    ) {
        if !self.permits(&reply.origin) {
            self.finish_step(reply, None, Ok(self.nack("Execution authority expired")));
            return;
        }
        let application = if let Some(TextEntryEvidence::UnknownFocus {
            application,
            window_id,
        }) = &entry
        {
            if self.config.unknown_text_focus != UnknownTextFocus::Confirm
                || application.trim().is_empty()
                || window_id.trim().is_empty()
            {
                self.review_observation = None;
                self.finish_step(
                    reply,
                    None,
                    Ok(ResultMsg::Failed("Text entry blocked".into())),
                );
                return;
            }
            Some(application.clone())
        } else {
            self.attempt
                .as_ref()
                .and_then(|a| a.resolved.get())
                .and_then(|pin| match &pin.step {
                    ResolvedStep::LaunchApp(id) => Some(id.clone()),
                    _ => None,
                })
        };
        self.review_ctrl = false;
        self.revoke_connections(true);
        self.motion.clear();
        self.status.state = Reviewing;
        self.status.review_id = Some(review_id);
        let original_bounds = if reply.local() {
            self.client_observation.as_ref().or(self.last.as_ref())
        } else {
            self.last.as_ref()
        }
        .map(|o| o.bounds);
        // An overlay can outlive a session. Review numbers restart, presentations do not.
        static NEXT_PRESENTATION_ID: AtomicU64 = AtomicU64::new(1);
        let presentation_id =
            NEXT_PRESENTATION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut work = self.work();
        work.capture_request = self.target_capture(&reply);
        let timeout = self.config.review_timeout;
        let prompt = ReviewPrompt {
            presentation_id,
            review_id,
            // The overlay needs an absolute bound even during its first draw.
            // The owner only arms the operator timer when the pin is ready.
            deadline: work.ctx.deadline,
            details: gate::details(&update, application),
        };
        // Poll only while the card is idle. The owner still services takeover,
        // cancellation and the original deadline while AX is in flight.
        let entry_watch = entry.clone().map(|original| {
            let desktop = self.desktop.clone();
            let policy = self.policy.clone();
            let attempt = self.attempt.clone().unwrap();
            Box::pin(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if let Err(reason) =
                        check_entry(desktop.as_ref(), &original, &policy, &attempt).await
                    {
                        return reason;
                    }
                }
            }) as BoxFuture<'static, _>
        });
        self.pending = Some(Pending {
            prompt: prompt.clone(),
            update: update.clone(),
            pin: None,
            entry: entry.clone(),
            entry_watch,
            origin: reply.origin.clone(),
            tool: reply.tool.take(),
            external: reply.external,
            exchange: reply.exchange,
            grant: reply.grant.take(),
            options: reply.options,
            withdrawn: false,
            rechecking: false,
        });
        let mut scene = self.scene();
        let context = self.hud_context();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(hold::release(&work.desktop)).await?;
                let frame = work.capture(work.capture_request.clone()).await?;
                if let Some(TextEntryEvidence::UnknownFocus {
                    application,
                    window_id,
                }) = &entry
                    && !frame.active_window.as_ref().is_some_and(|window| {
                        window.app.as_ref() == Some(application) && window.id == *window_id
                    })
                {
                    return Err(ControlError::ReviewRejected(ReviewRejection::FocusChanged));
                }
                scene.bounds = frame.bounds;
                let pin = if let Some(pin) = work.attempt.as_ref().and_then(|a| a.resolved.get()) {
                    ResolvedAction {
                        observation_id: frame.observation_id,
                        ..pin.clone()
                    }
                } else if let Update::Ready(Action::Wait(delay)) = update {
                    ResolvedAction::wait(&frame, delay)
                } else {
                    work.resolve(&update, &frame, original_bounds.unwrap_or(frame.bounds))
                        .await?
                };
                if !gate::on_display(&pin, &frame.monitors) {
                    return Err(ControlError::InvalidRequest(
                        "Target outside captured display".into(),
                    ));
                }
                if let Some(a) = &work.attempt {
                    work.evaluate(&frame, &pin).await?;
                    a.progress.lock().unwrap().evidence.reviewed =
                        Some(work.target(&frame, None).await?.observation);
                }
                work.recheck_entry(entry.as_ref()).await?;
                work.present_review(scene, context, prompt, pin.preview(), timeout)
                    .await?;
                Ok(pin)
            }
            .await;
            (work, Completion::Proposed(reply, result))
        }));
    }

    pub(super) async fn cancel_review(&mut self, id: u64) -> Result<(), ControlError> {
        if self.status.review_id != Some(id) {
            return Err(ControlError::InvalidRequest("No matching review".into()));
        }
        self.pause_for(PauseCause::Operator).await
    }

    pub(super) fn finish_review(
        &mut self,
        approval: ReviewApproval,
        reply: Option<Destination>,
        result: Result<ResultMsg, ControlError>,
    ) {
        self.finalize_active_step(&result);
        let outcome_result = result.map_err(Arc::new);
        // The original submitter has already received its Nack. The brain and
        // instant command consume the same message as an unreviewed action.
        let mut message = match &outcome_result {
            Ok(message) => message.clone(),
            Err(error) => ResultMsg::Failed(error.to_string()),
        };
        if let Some(mut run) = self.block.take()
            && let std::ops::ControlFlow::Break(block_msg) =
                run.advance(Ok(message.clone()), self.status.state)
        {
            message = block_msg;
        }
        if let Some(reply) = reply {
            self.respond(reply, Ok(message));
        }
        let _ = self.outcomes.send((approval.review_id(), outcome_result));
    }

    pub(super) async fn reject_review(&mut self, reason: ReviewRejection) -> ResultMsg {
        let _ = self.pause_for(PauseCause::Review(reason)).await;
        let message = match reason {
            ReviewRejection::Withdrawn => "Tool call cancelled before confirmation",
            ReviewRejection::Expired => "Review expired",
            ReviewRejection::AuthorityLost => "Execution authority expired",
            _ => crate::ui_copy::ERR_DRIFT_CANCELLED,
        };
        ResultMsg::Failed(message.into())
    }

    async fn refuse_withdrawn(&mut self, approval: ReviewApproval) {
        let failure = self.reject_review(ReviewRejection::Withdrawn).await;
        self.finish_review(approval, None, Ok(failure));
    }

    pub(super) async fn activate_review(&mut self, id: u64, origin: ReviewOrigin) {
        if origin == ReviewOrigin::PhysicalShortcut
            && !self.desktop.capabilities().keyboard_confirmation
        {
            self.report_error("Keyboard confirmation unavailable. Click Confirm on the desktop.");
            return;
        }
        let Some(pending) = self.pending.as_ref().filter(|pending| {
            pending.prompt.review_id == id
                && Instant::now() < pending.prompt.deadline
                && self.permits(&pending.origin)
                && self.intervention_available()
        }) else {
            let _ = self.outcomes.send((
                id,
                Err(Arc::new(ControlError::InvalidRequest(
                    "No matching review".into(),
                ))),
            ));
            return;
        };
        // The first eligible activation owns recheck. Cancel remains independent.
        if self.job.is_some() {
            return;
        }
        let approval = ReviewApproval {
            review_id: id,
            presentation_id: pending.prompt.presentation_id,
            origin,
            proposal: pending.origin.clone(),
            still_source: self
                .last
                .as_ref()
                .filter(|_| matches!(pending.update, Update::StillExport))
                .cloned()
                .map(Box::new),
        };
        if pending.withdrawn {
            self.refuse_withdrawn(approval).await;
            return;
        }
        let Some(pin) = pending.pin.clone() else {
            return;
        };
        let entry = pending.entry.clone();
        let baseline = (pin.observation_id, pin.bounds);
        let mut work = self.work();
        let nodes = work.semantic.as_ref().map(|_| pending.update.clone());
        let mut scene = self.scene();
        scene.pill = PillState::Running;
        let context = self.hud_context();
        self.motion.clear();
        self.pending.as_mut().unwrap().rechecking = true;
        self.job = Some(Box::pin(async move {
            let result = async {
                let Some(before) = work
                    .last
                    .clone()
                    .filter(|o| (o.observation_id, o.bounds) == baseline)
                else {
                    return Err(ControlError::ReviewRejected(
                        ReviewRejection::EvidenceUnavailable,
                    ));
                };
                let after = work.capture(work.capture_request.clone()).await?;
                gate::recheck(&before, &after, &pin).map_err(ControlError::ReviewRejected)?;
                if let Some(update) = nodes {
                    work.check_nodes(&update, &after).await.map_err(|code| {
                        work.attempt.as_ref().unwrap().refuse(code);
                        ControlError::ReviewRejected(if code == RefusalCode::ProtectedEntry {
                            ReviewRejection::EntryBlocked
                        } else {
                            ReviewRejection::TargetChanged
                        })
                    })?;
                }
                work.recheck_policy_target(&after).await?;
                work.recheck_entry(entry.as_ref()).await?;
                work.wait(work.overlay.present_hud(scene, context)).await?;
                // Keep the original evidence, withdrawal and deadline live
                // through the last capture, before handing off to execution.
                work.refresh_review(&before, &pin).await?;
                let fresh = work.last.as_ref().unwrap();
                work.recheck_policy_target(fresh).await?;
                if let Some(a) = &work.attempt {
                    a.progress.lock().unwrap().evidence.rechecked =
                        Some(work.target(fresh, None).await?.observation);
                }
                work.recheck_entry(entry.as_ref()).await
            }
            .await;
            (work, Completion::Rechecked(approval, result))
        }));
    }

    pub(super) async fn rechecked(
        &mut self,
        approval: ReviewApproval,
        result: Result<(), ControlError>,
    ) {
        let pending = self
            .pending
            .take()
            .expect("recheck belongs to active review");
        // A withdrawal can also arrive during the asynchronous screen capture.
        if pending.withdrawn {
            self.refuse_withdrawn(approval).await;
            return;
        }
        let reply = Destination {
            options: pending.options,
            still: matches!(pending.update, Update::StillExport),
            tool: pending.tool,
            external: pending.external,
            exchange: pending.exchange,
            grant: pending.grant,
            ..Destination::new(pending.origin)
        };
        self.status.review_id = None;
        let pin = pending
            .pin
            .expect("only a presented review can be approved");
        let reason = match result {
            Ok(()) if Instant::now() >= pending.prompt.deadline => ReviewRejection::Expired,
            Ok(())
                if !self.permits(&approval.proposal)
                    || approval.proposal != reply.origin
                    || !self.intervention_available()
                    || approval.presentation_id() != pending.prompt.presentation_id =>
            {
                ReviewRejection::AuthorityLost
            }
            Ok(()) => {
                self.review_fact(approval.review_id(), ReviewDisposition::Accepted);
                if reply.external {
                    self.remote
                        .transition(crate::host::ExternalTurnState::Executing);
                }
                self.status.state = Running;
                self.execute(pending.update, reply, Some((approval, pin, pending.entry)));
                return;
            }
            Err(ControlError::ReviewRejected(reason)) => reason,
            Err(error) => {
                self.report_error(&error);
                let _ = self
                    .pause_for(PauseCause::Review(ReviewRejection::EvidenceUnavailable))
                    .await;
                self.finish_review(approval, Some(reply), Err(error));
                return;
            }
        };
        self.review_fact(approval.review_id(), ReviewDisposition::Rejected(reason));
        let mut node_refusal = None;
        if let Some(a) = &self.attempt {
            let code = a
                .progress
                .lock()
                .unwrap()
                .refusal
                .unwrap_or(RefusalCode::StaleTarget);
            if a.semantic.is_some()
                && matches!(
                    reason,
                    ReviewRejection::FocusChanged
                        | ReviewRejection::DisplayChanged
                        | ReviewRejection::TargetChanged
                        | ReviewRejection::EntryBlocked
                )
            {
                node_refusal = Some(ResultMsg::Failed(code.label().into()));
            }
            a.refuse(code);
        }
        let failure = self.reject_review(reason).await;
        self.finish_review(approval, Some(reply), Ok(node_refusal.unwrap_or(failure)));
    }
}
