//! One in-flight operation. Only the owner polls this future, so cancellation
//! never leaves a detached task able to inject input into a later generation.
use std::future::Future;
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
use crate::desktop::xdg::resolve_launch_target;
use crate::{
    desktop::{
        FocusMatch, InterventionSource, Primitive, TextEntryEvidence, focus::pick_focus_window,
    },
    models::{Check, Ctx, Decider, Motor, MotorGoal, OsPredicate, Verify, motor::telemetry},
    overlay::{
        ConfirmPreview, HudContext, HudPresentation, PillState, ReviewPrompt, Scene,
        TrustedPresentation,
    },
};

use super::owner::session::Location;
use super::*;

pub(super) struct SemanticBinding {
    pub source: crate::host::observation::SemanticSource,
    pub sample: crate::desktop::SemanticSnapshot,
    pub geometry: Option<crate::desktop::WindowGeometry>,
    pub monitors: Vec<crate::desktop::MonitorInfo>,
}

impl Update {
    pub(super) fn node_ids(&self) -> impl Iterator<Item = u64> {
        let targets = match self {
            Self::Ready(
                Action::Move { target }
                | Action::Click { target, .. }
                | Action::Scroll { target, .. }
                | Action::Inspect {
                    target: Some(target),
                },
            ) => [Some(target), None],
            Self::Ready(Action::Drag { from, to }) => [Some(from), Some(to)],
            _ => [None, None],
        };
        targets.into_iter().filter_map(|target| match target {
            Some(Target::Node(id)) => Some(*id),
            _ => None,
        })
    }
}

pub(super) struct Work {
    pub ctx: Ctx,
    pub attempt: Option<Arc<execution::Attempt>>,
    pub binding: SurfaceBinding,
    pub topology: u64,
    pub semantic: Option<Arc<SemanticBinding>>,
    pub policy: Arc<execution::Policy>,
    pub pacing: ActionPacing,
    pub post_action: PostAction,
    pub entry: Option<TextEntryEvidence>,
    pub desktop: Arc<dyn DesktopBackend>,
    pub verify: Arc<dyn Verify>,
    pub motor: Arc<dyn Motor>,
    pub decider: Arc<dyn Decider>,
    pub decider_calls_saved: u64,
    pub continuous: bool,
    pub marker: Option<OverlayShape>,
    pub location: Option<Location>,
    pub overlay: Arc<dyn Overlay>,
    pub capture_request: CaptureRequest,
    /// Client captures return to their own slot and never become Brain feedback.
    pub client_frame: bool,
    pub last: Option<Observation>,
}

// A sequence of inconclusive tool results must not drive an unbounded
// re-plan / re-apply loop, even if the model varies its proposed coordinates.
#[derive(Default)]
pub(super) struct VerifyBudget {
    misses: u8,
}

impl VerifyBudget {
    pub fn exhausted(&mut self, result: &Result<ResultMsg, ControlError>) -> bool {
        match result {
            Ok(ResultMsg::Verified(Evidence {
                verdict: Verdict::Confirmed { .. },
                ..
            })) => self.misses = 0,
            Ok(ResultMsg::Verified(_) | ResultMsg::AppliedUnverified { .. }) => self.misses += 1,
            _ => return false,
        }
        self.misses >= 3
    }
}

impl Work {
    /// Node numbers are local to a traversal. They are never motor queries.
    pub(super) fn node_location(
        &self,
        id: u64,
        screen: Rect,
    ) -> Result<(NormPoint, Rect), RefusalCode> {
        let binding = self.semantic.as_ref().ok_or(RefusalCode::StaleContext)?;
        let node = binding
            .sample
            .nodes
            .iter()
            .find(|n| u64::from(n.id) == id)
            .ok_or(RefusalCode::StaleTarget)?;
        if node.protected {
            return Err(RefusalCode::ProtectedEntry);
        }
        let bounds = node.bounds.ok_or(RefusalCode::StaleTarget)?;
        let center =
            crate::models::motor::center(bounds, screen).map_err(|_| RefusalCode::StaleTarget)?;
        Ok((center, bounds))
    }

    /// Re-sample off the input loop, before policy and again after confirmation.
    /// The press edge still uses only the ordinary lightweight native preflight.
    pub(super) async fn check_nodes(
        &self,
        update: &Update,
        frame: &Observation,
    ) -> Result<bool, RefusalCode> {
        use RefusalCode::{ProtectedEntry, StaleContext, StaleTarget};
        let binding = self.semantic.as_ref().ok_or(StaleContext)?;
        let sample = &binding.sample;
        if self.binding.kind != SurfaceKind::Native
            || sample.binding != self.binding.reference
            || sample.topology_revision != self.topology
            || frame.monitors != binding.monitors
        {
            return Err(StaleContext);
        }
        let window = binding.geometry.ok_or(StaleTarget)?;
        if self.desktop.window_identity(frame).as_ref() != Some(&sample.window)
            || execution::window_geometry(self.desktop.as_ref(), frame) != Some(window)
        {
            return Err(StaleTarget);
        }
        for id in update.node_ids() {
            let (center, bounds) = self.node_location(id, frame.bounds)?;
            let visible = window.visible_frame_bounds.unwrap_or(window.outer_bounds);
            crate::models::motor::center(bounds, visible).map_err(|_| StaleTarget)?;
            let point = center.to_pixel(frame.bounds).map_err(|_| StaleTarget)?;
            if (!frame.monitors.is_empty()
                && !frame
                    .monitors
                    .iter()
                    .any(|m| m.bounds.contains(point.0, point.1)))
                || self
                    .hit_window(point, &sample.window)
                    .await?
                    .is_some_and(|hit| hit != sample.window)
            {
                return Err(StaleTarget);
            }
        }
        let live = self
            .wait(binding.source.snapshot())
            .await
            .map_err(|_| StaleContext)?;
        if live.sampled_mono_us < sample.sampled_mono_us || live.window != sample.window {
            return Err(StaleTarget);
        }
        let mut review = false;
        for id in update.node_ids() {
            let node = live
                .nodes
                .iter()
                .find(|n| u64::from(n.id) == id)
                .ok_or(StaleTarget)?;
            if node.protected {
                return Err(ProtectedEntry);
            }
            if !sample.nodes.contains(node) {
                return Err(StaleTarget);
            }
            review |= node.name.as_deref().is_some_and(gate::destructive);
        }
        Ok(review)
    }

    // A short advisory call may expire independently of the enclosing action.
    pub(super) async fn decide<T>(
        &self,
        start: impl FnOnce(&dyn Decider, Ctx) -> crate::models::decider::Decision<T>,
    ) -> Result<T, ModelError> {
        let deadline = self
            .ctx
            .deadline
            .min(Instant::now() + Duration::from_millis(2500));
        let token = self.ctx.cancellation_token.child_token();
        let _cancel = token.clone().drop_guard();
        let ctx = Ctx {
            deadline,
            cancellation_token: token,
            ..self.ctx.clone()
        };
        tokio::select! {
            biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(ModelError::DeadlineExceeded),
            result = start(self.decider.as_ref(), ctx) => result,
        }
    }

    pub async fn wait<T, E: Into<ControlError>>(
        &self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, ControlError> {
        tokio::select! {
            biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled.into()),
            _ = tokio::time::sleep_until(self.ctx.deadline) => {
                self.ctx.cancellation_token.cancel();
                Err(ModelError::DeadlineExceeded.into())
            }
            result = future => result.map_err(Into::into),
        }
    }

    pub(super) async fn present_review(
        &self,
        mut scene: Scene,
        mut context: HudContext,
        mut prompt: ReviewPrompt,
        preview: Option<ConfirmPreview>,
        timeout: Duration,
    ) -> Result<(), ControlError> {
        scene.shapes.clear();
        self.wait(self.overlay.present_trusted(
            scene.clone(),
            context.clone(),
            TrustedPresentation::DesktopReview {
                prompt: prompt.clone(),
                preview: preview.clone(),
            },
        ))
        .await?;
        // The trusted slot has acknowledged the draw. Synchronize its immutable
        // countdown with the owner, keeping the same target and presentation ID
        // so the native 250 ms settle guard is neither bypassed nor restarted.
        prompt.deadline = Instant::now() + timeout;
        scene.pill = PillState::Reviewing(prompt.clone());
        context.presentation =
            HudPresentation::Trusted(TrustedPresentation::DesktopReview { prompt, preview });
        self.wait(self.overlay.present_hud(scene, context)).await
    }

    pub(super) async fn capture_raw(
        &self,
        request: CaptureRequest,
        stop: Option<&CancellationToken>,
    ) -> Result<Observation, ControlError> {
        if stop.is_some_and(CancellationToken::is_cancelled)
            || self.ctx.cancellation_token.is_cancelled()
        {
            return Err(ModelError::Cancelled.into());
        }
        if Instant::now() >= self.ctx.deadline {
            self.ctx.cancellation_token.cancel();
            return Err(ModelError::DeadlineExceeded.into());
        }
        let observe = async {
            self.wait(self.overlay.hide_for_capture()).await?;
            self.wait(self.desktop.observe(request)).await
        };
        let result = match stop {
            Some(local) => tokio::select! {
                biased;
                _ = local.cancelled() => Err(ModelError::Cancelled.into()),
                frame = observe => frame,
            },
            None => observe.await,
        };
        // Local playback completion must drain restoration without cancelling the command.
        let restored = self.overlay.restore_after_capture().await;
        match result {
            Ok(observation) => {
                restored?;
                Ok(observation)
            }
            Err(ControlError::Model(ModelError::Cancelled))
                if stop.is_some_and(CancellationToken::is_cancelled)
                    && !self.ctx.cancellation_token.is_cancelled() =>
            {
                restored?;
                Err(ModelError::Cancelled.into())
            }
            Err(err) => Err(err),
        }
    }

    pub async fn release_all(&self) -> Result<(), ControlError> {
        let started = Instant::now();
        let result = self.desktop.release_all_inputs().await;
        telemetry::record_release(started.elapsed());
        Ok(result?)
    }

    pub async fn capture(&mut self, request: CaptureRequest) -> Result<Observation, ControlError> {
        let observation = self.capture_raw(request.clone(), None).await?;
        self.capture_request = request;
        self.last = Some(observation.clone());
        Ok(observation)
    }

    pub async fn before(&mut self) -> Result<Observation, ControlError> {
        match &self.last {
            Some(value) => Ok(value.clone()),
            None => self.capture(self.capture_request.clone()).await,
        }
    }

    // A failed refresh after an input cannot leave its original frame current.
    pub async fn after(&mut self, receipt: Receipt) -> Result<Observation, ResultMsg> {
        self.last = None;
        self.capture(self.capture_request.clone())
            .await
            .map_err(|err| ResultMsg::AppliedUnverified {
                receipt,
                reason: format!("Action executed. Capture failed: {err}"),
            })
    }

    pub(super) async fn apply_now(
        &self,
        id: u64,
        primitive: Primitive,
    ) -> Result<Receipt, ControlError> {
        if self.ctx.cancellation_token.is_cancelled() {
            return Err(DesktopError::Cancelled.into());
        }
        if self
            .ctx
            .execution_mode
            .is_stricter_than(ExecutionMode::StepConfirm)
        {
            return Err(ControlError::InvalidRequest(
                "Desktop input disabled".into(),
            ));
        }
        self.apply_edge(id, primitive, None, self.ctx.deadline)
            .await
    }

    pub(super) async fn apply_edge(
        &self,
        id: u64,
        primitive: Primitive,
        press: Option<NormPoint>,
        deadline: Instant,
    ) -> Result<Receipt, ControlError> {
        use DispatchDisposition::*;
        let a = self.attempt.as_ref().ok_or(ControlError::Unavailable)?;
        if a.effect != Effect::DesktopInput || self.binding.kind != SurfaceKind::Native {
            return Err(a.refuse(RefusalCode::InputUnavailable));
        }
        let frame = self
            .last
            .as_ref()
            .ok_or(DesktopError::StaleObservation(id))?;
        let deadline = deadline.min(a.deadline).min(self.ctx.deadline);
        let release = matches!(primitive, Primitive::Release { .. });
        let sampled_move =
            <dyn DesktopBackend>::sample_timing() && matches!(primitive, Primitive::Move { .. });
        let target = |point: NormPoint| -> Result<ResolvedTarget, DesktopError> {
            Ok(ResolvedTarget {
                point: point.to_pixel(frame.bounds)?,
                bounds: None,
            })
        };
        let anchor = match &primitive {
            Primitive::Move { point }
            | Primitive::Click { point, .. }
            | Primitive::Scroll { target: point, .. }
            | Primitive::Drag { from: point, .. } => Some(target(*point)?.point),
            Primitive::Press { .. } => {
                Some(target(press.ok_or(DesktopError::StaleObservation(id))?)?.point)
            }
            _ => None,
        };
        if a.bound.get().is_none() && !release {
            let step = match &primitive {
                Primitive::Move { point } => ResolvedStep::Move(target(*point)?),
                Primitive::Click {
                    point,
                    button,
                    count,
                } => ResolvedStep::Click {
                    target: target(*point)?,
                    button: *button,
                    count: *count,
                },
                Primitive::Drag { from, to, .. } => ResolvedStep::Drag {
                    from: target(*from)?,
                    to: target(*to)?,
                },
                Primitive::Scroll { target: p, delta } => ResolvedStep::Scroll {
                    target: target(*p)?,
                    delta: *delta,
                },
                Primitive::Key { chord } => ResolvedStep::Key {
                    chord: chord.clone(),
                },
                Primitive::Text(text) => ResolvedStep::Text(text.clone()),
                _ => return Err(a.refuse(RefusalCode::StaleContext)),
            };
            self.evaluate(
                frame,
                &ResolvedAction {
                    observation_id: id,
                    bounds: frame.bounds,
                    step,
                },
            )
            .await?;
        }
        let pin = if release || sampled_move {
            None
        } else {
            Some(self.preflight(frame, anchor).await?)
        };
        if !release && (Instant::now() >= deadline || self.ctx.cancellation_token.is_cancelled()) {
            return Err(DesktopError::Cancelled.into());
        }
        let sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let action = self.desktop.apply_paced(
            id,
            primitive,
            self.pacing,
            self.ctx.cancellation_token.clone(),
        );
        let result = if let Some(pin) = pin {
            self.wait(<dyn DesktopBackend>::with_target(
                pin,
                deadline,
                sent.clone(),
                action,
            ))
            .await
        } else {
            self.wait(action).await
        };
        match &result {
            Ok(_) => a.mark(id, Dispatched),
            Err(ControlError::Desktop(DesktopError::Preflight(code))) => {
                a.refuse(*code);
                if sent.load(std::sync::atomic::Ordering::Relaxed) {
                    a.mark(id, Partial);
                }
            }
            Err(_) if sent.load(std::sync::atomic::Ordering::Relaxed) => a.mark(id, Partial),
            Err(_) => a.mark(id, Uncertain),
        }
        result
    }

    pub(super) fn record_pointer(
        &mut self,
        frame: &Observation,
        from: Option<NormPoint>,
        to: NormPoint,
    ) -> Result<(), DesktopError> {
        self.location = Some(Location::new(
            frame,
            from.map(|point| point.to_pixel(frame.bounds)).transpose()?,
            to.to_pixel(frame.bounds)?,
        )?);
        Ok(())
    }

    pub async fn apply(
        &mut self,
        frame: &Observation,
        primitive: Primitive,
    ) -> Result<Receipt, ControlError> {
        match primitive {
            Primitive::Move { point }
            | Primitive::Click { point, .. }
            | Primitive::Scroll { target: point, .. } => self.record_pointer(frame, None, point)?,
            Primitive::Drag { from, to, .. } => self.record_pointer(frame, Some(from), to)?,
            _ => {}
        }
        // Even a backend returning immediately must give pending takeover events
        // a chance to preempt the next primitive in a burst.
        tokio::task::yield_now().await;
        #[cfg(target_os = "macos")]
        if let Some(focus @ TextEntryEvidence::UnknownFocus { .. }) = self.entry.take() {
            let apply = self.apply_now(frame.observation_id, primitive);
            return crate::desktop::macos::protected::with_reviewed_focus(focus, apply).await;
        }
        self.apply_now(frame.observation_id, primitive).await
    }

    pub(super) async fn resolve(
        &self,
        update: &Update,
        frame: &Observation,
        source: Rect,
    ) -> Result<ResolvedAction, ControlError> {
        let step = match update {
            Update::StillExport => ResolvedStep::StillExport,
            Update::Ready(Action::Move { target }) => {
                ResolvedStep::Move(self.locate(frame, source, target).await?)
            }
            Update::Ready(Action::Click {
                target,
                button,
                count,
            }) => ResolvedStep::Click {
                target: self.locate(frame, source, target).await?,
                button: *button,
                count: *count,
            },
            Update::Ready(Action::Scroll { target, delta }) => ResolvedStep::Scroll {
                target: self.locate(frame, source, target).await?,
                delta: *delta,
            },
            Update::Ready(Action::Drag { from, to }) => ResolvedStep::Drag {
                from: self.locate(frame, source, from).await?,
                to: self.locate(frame, source, to).await?,
            },
            Update::Ready(Action::Key { chord }) => ResolvedStep::Key {
                chord: chord.clone(),
            },
            Update::Ready(Action::Text(text)) => ResolvedStep::Text(text.clone()),
            Update::SemanticAction { intent, target, .. } => {
                match intent.to_ascii_lowercase().as_str() {
                    "open_url" => ResolvedStep::OpenUrl(target.clone()),
                    #[cfg(target_os = "linux")]
                    name @ "launch_app" if native::validate_target(name, target).is_ok() => {
                        let id = self.wait(resolve_launch_target(target.clone())).await?;
                        ResolvedStep::LaunchApp(id)
                    }
                    "launch_app" => ResolvedStep::LaunchApp(target.clone()),
                    "focus_window" => ResolvedStep::FocusWindow(target.clone()),
                    "clipboard_paste" if target.is_empty() => ResolvedStep::Key {
                        chord: self.desktop.paste_chord(),
                    },
                    "clipboard_paste" => ResolvedStep::Text(target.clone()),
                    name if name == "click" || gate::destructive(name) => ResolvedStep::Click {
                        target: self
                            .locate(frame, source, &Target::Query(target.clone()))
                            .await?,
                        button: MouseButton::Left,
                        count: 1,
                    },
                    _ => {
                        return Err(ControlError::InvalidRequest(
                            "Unsupported semantic action".into(),
                        ));
                    }
                }
            }
            Update::Block(_) => {
                return Err(ControlError::InvalidRequest(
                    "Action block resolution pending scheduler integration".into(),
                ));
            }
            _ => {
                return Err(ControlError::InvalidRequest(
                    "Unsupported desktop action".into(),
                ));
            }
        };
        Ok(ResolvedAction {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step,
        })
    }

    pub(super) async fn refresh_review(
        &mut self,
        before: &Observation,
        pin: &ResolvedAction,
    ) -> Result<(), ControlError> {
        let fresh = self.capture(self.capture_request.clone()).await?;
        gate::recheck(before, &fresh, pin).map_err(ControlError::ReviewRejected)
    }

    async fn drive_fresh(
        &mut self,
        before: &mut Observation,
        goal: MotorGoal,
        pin: Option<&ResolvedAction>,
    ) -> Result<(Receipt, Option<Rect>), ControlError> {
        if let Some(pin) = pin {
            let point = |(x, y)| NormPoint::from_pixel(before.bounds, x, y);
            let primitive = match pin.step {
                ResolvedStep::Move(target) => Primitive::Move {
                    point: point(target.point)?,
                },
                ResolvedStep::Click {
                    target,
                    button,
                    count,
                } => Primitive::Click {
                    point: point(target.point)?,
                    button,
                    count,
                },
                ResolvedStep::Scroll { target, delta } => Primitive::Scroll {
                    target: point(target.point)?,
                    delta,
                },
                ResolvedStep::Drag { from, to } => Primitive::Drag {
                    from: point(from.point)?,
                    to: point(to.point)?,
                    button: MouseButton::Left,
                },
                _ => {
                    return Err(ControlError::ReviewRejected(
                        ReviewRejection::EvidenceUnavailable,
                    ));
                }
            };
            let roi = match pin.step {
                ResolvedStep::Click { target, .. } | ResolvedStep::Scroll { target, .. } => {
                    motion::target_roi(before.bounds, target, None)
                }
                ResolvedStep::Drag { from, to } => {
                    motion::target_roi(before.bounds, from, Some(to))
                }
                _ => None,
            };
            let receipt = self.apply(before, primitive).await?;
            return Ok((receipt, roi));
        }
        if self.continuous
            && motion::needs_continuous_samples(&goal)
            && before.captured_at.elapsed() >= motion::FRAME_PERIOD
        {
            *before = self.capture(self.capture_request.clone()).await?;
        }
        self.drive(before, goal).await
    }

    /// Refresh the live foreground observation whenever `before` appears to
    /// match the requested window (whether `before` came from cache or from
    /// before async `list_windows()`), updating `Owner`'s progress baseline so
    /// subsequent activation compares live pre-activation against post-activation.
    async fn confirm_already_focused(
        &mut self,
        before: &mut Observation,
        before_out: Option<&mut Observation>,
        started_at: Instant,
        matches: impl Fn(&Observation) -> bool,
    ) -> Result<Option<ResultMsg>, ControlError> {
        if !matches(before) {
            return Ok(None);
        }
        *before = self.capture(self.capture_request.clone()).await?;
        if let Some(baseline) = before_out {
            *baseline = before.clone();
        }
        Ok(matches(before).then(|| {
            self.attempt
                .as_ref()
                .unwrap()
                .mark(before.observation_id, DispatchDisposition::AlreadySatisfied);
            ResultMsg::Verified(Evidence {
                observation_id: before.observation_id,
                verdict: Verdict::Confirmed {
                    reason: "Window already focused".into(),
                },
                elapsed: started_at.elapsed(),
            })
        }))
    }

    pub(super) async fn export_still(
        &self,
        settings: crate::config::ScreenshotSettings,
        original: Option<Box<Observation>>,
        mut scene: Scene,
        mut context: HudContext,
    ) -> ResultMsg {
        use crate::i18n::MsgKey::{StillExportFailed, StillExportSaved, StillExportSaving};
        let save = async {
            let source = match original {
                Some(frame) => *frame,
                None => self
                    .capture_raw(self.capture_request.clone(), None)
                    .await
                    .ok()?,
            };
            if source.observation_id == 0
                || source.frame.len() > crate::desktop::FRAME_HISTORY_BYTES
                || !self.overlay.is_visible_surface()
            {
                return None;
            }
            scene.shapes.clear();
            context.notice = Some(StillExportSaving);
            self.wait(self.overlay.present_hud(scene.clone(), context.clone()))
                .await
                .ok()?;
            let cancel = self.ctx.cancellation_token.clone();
            let pixels = source.frame.clone();
            let staged = tokio::task::spawn_blocking(move || {
                let mut png = std::io::Cursor::new(Vec::new());
                pixels.write_to(&mut png, image::ImageFormat::Png).ok()?;
                crate::screenshots::stage_png(&settings, png.get_ref(), &cancel).ok()
            })
            .await
            .ok()??;
            // Poll any queued cancellation before allowing publication.
            tokio::task::yield_now().await;
            if self.ctx.cancellation_token.is_cancelled()
                || Instant::now() >= self.ctx.deadline
                || !self.overlay.is_visible_surface()
            {
                return None;
            }
            self.preflight(&source, None).await.ok()?;
            tokio::task::spawn_blocking(move || staged.commit())
                .await
                .ok()?
                .ok()?;
            self.attempt
                .as_ref()?
                .mark(source.observation_id, DispatchDisposition::Dispatched);
            Some(source.observation_id)
        }
        .await;
        if !self.ctx.cancellation_token.is_cancelled() {
            context.notice = Some(if save.is_some() {
                StillExportSaved
            } else {
                StillExportFailed
            });
            let _ = self.wait(self.overlay.present_hud(scene, context)).await;
        }
        save.map_or_else(
            || ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into()),
            |observation_id| ResultMsg::StillExported { observation_id },
        )
    }

    pub async fn execute(
        &mut self,
        update: Update,
        instant: bool,
        pin: Option<&ResolvedAction>,
        before_out: Option<&mut Observation>,
    ) -> Result<ResultMsg, ControlError> {
        telemetry::scope_motion(self.execute_inner(update, instant, pin, before_out)).await
    }

    async fn before_native(
        &self,
        frame: &Observation,
        destination: Option<&str>,
        focus: Option<&str>,
    ) -> Result<(), ControlError> {
        let a = self.attempt.as_ref().unwrap();
        if a.bound.get().is_none()
            && let Some(query) = focus
        {
            // A focus lookup can refresh its baseline while enumerating windows.
            self.evaluate(
                frame,
                &ResolvedAction {
                    observation_id: frame.observation_id,
                    bounds: frame.bounds,
                    step: ResolvedStep::FocusWindow(query.into()),
                },
            )
            .await?;
        }
        if self.binding.kind != SurfaceKind::Native
            || a.bound
                .get()
                .and_then(|b| b.request().destination.as_ref())
                .is_some_and(|w| Some(w.id.as_str()) != destination)
        {
            return Err(a.refuse(RefusalCode::StaleTarget));
        }
        self.preflight(frame, None).await?;
        a.mark(frame.observation_id, DispatchDisposition::Uncertain);
        Ok(())
    }

    async fn execute_inner(
        &mut self,
        update: Update,
        instant: bool,
        pin: Option<&ResolvedAction>,
        before_out: Option<&mut Observation>,
    ) -> Result<ResultMsg, ControlError> {
        if self.ctx.cancellation_token.is_cancelled() {
            return Err(ModelError::Cancelled.into());
        }
        if let Update::Ready(Action::Wait(delay)) = update {
            let started_at = Instant::now();
            let until = started_at
                .checked_add(delay)
                .ok_or_else(|| ControlError::InvalidRequest("Invalid wait".into()))?;
            self.wait(async {
                tokio::time::sleep_until(until).await;
                Ok::<_, ModelError>(())
            })
            .await?;
            let observation_id = self
                .last
                .as_ref()
                .map(|o| o.observation_id)
                .unwrap_or_default();
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                },
                None,
            ));
        }
        if matches!(
            update,
            Update::Ready(Action::Inspect {
                target: Some(Target::Node(_))
            })
        ) {
            let frame = self.capture(self.capture_request.clone()).await?;
            if let Err(code) = self.check_nodes(&update, &frame).await {
                return Ok(ResultMsg::Failed(code.label().into()));
            }
        }
        if matches!(update, Update::Ready(Action::Inspect { target: None })) {
            let started_at = Instant::now();
            let observation_id = self
                .capture(self.capture_request.clone())
                .await?
                .observation_id;
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                },
                None,
            ));
        }
        match gate::effect(&update) {
            gate::Effect::ReadOnly => {}
            gate::Effect::ExternalInput => {
                // The native worker has no external dispatch path.
                return Ok(ResultMsg::Failed("adapter_unavailable".into()));
            }
            gate::Effect::StillExport => {
                return Ok(ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into()));
            }
            gate::Effect::DesktopInput => {
                let permitted = if pin.is_some() {
                    ExecutionMode::StepConfirm
                } else {
                    ExecutionMode::Standard
                };
                if self.ctx.execution_mode.is_stricter_than(permitted) {
                    return Ok(ResultMsg::Failed(
                        "Desktop input not authorized in this mode".into(),
                    ));
                }
            }
        }
        let mut before = if instant && matches!(update, Update::Ready(Action::Key { .. })) {
            let fresh = if pin.is_some() {
                self.before().await?
            } else {
                self.capture(self.capture_request.clone()).await?
            };
            if !instant::is_browser(fresh.active_window.as_ref()) {
                return Ok(ResultMsg::Failed(
                    "Focused window is no longer a browser".into(),
                ));
            }
            fresh
        } else {
            self.before().await?
        };
        let mut id = before.observation_id;
        let started_at = Instant::now();
        let mut predicate = None;
        let mut resolved_window_id: Option<String> = None;
        let mut grounded = false;
        let mut effect = String::new();
        let (receipt, target_roi) = match update {
            Update::SemanticAction {
                intent,
                target,
                expected_effect,
            } => {
                effect = expected_effect;
                match intent.to_ascii_lowercase().as_str() {
                    "clipboard_paste" => {
                        let primitive = if target.is_empty() {
                            Primitive::Key {
                                chord: self.desktop.paste_chord(),
                            }
                        } else {
                            Primitive::Text(target)
                        };
                        (self.apply(&before, primitive).await?, None)
                    }
                    "focus_window" => {
                        native::validate_focus_target(&target)?;
                        if let Some(candidates) = self.wait(self.desktop.list_windows()).await? {
                            match pick_focus_window(&candidates, &target) {
                                FocusMatch::Unique(chosen) => {
                                    if let Some(confirmed) = self
                                        .confirm_already_focused(
                                            &mut before,
                                            before_out,
                                            started_at,
                                            |obs| {
                                                obs.active_window.as_ref().is_some_and(|active| {
                                                    active.id.eq_ignore_ascii_case(&chosen.id)
                                                })
                                            },
                                        )
                                        .await?
                                    {
                                        return Ok(confirmed);
                                    }
                                    id = before.observation_id;
                                    self.before_native(&before, Some(&chosen.id), Some(&target))
                                        .await?;
                                    let activated = self
                                        .wait(self.desktop.focus_window_by_id(&chosen.id))
                                        .await?;
                                    // A unique ID or app can still have a shared title.
                                    // Never retry by title if it loses that distinction.
                                    if !activated
                                        && matches!(
                                            pick_focus_window(&candidates, &chosen.title),
                                            FocusMatch::Unique(window) if window.id == chosen.id
                                        )
                                    {
                                        // The exact-ID check below reports the real
                                        // outcome, so a fallback that exits non-zero
                                        // (AppActivate sometimes does after it has
                                        // focused the window) must not end the step.
                                        // Cancellation and deadline errors still do.
                                        self.before_native(
                                            &before,
                                            Some(&chosen.id),
                                            Some(&target),
                                        )
                                        .await?;
                                        match self
                                            .wait(native::launch("focus_window", &chosen.title))
                                            .await
                                        {
                                            Ok(())
                                            | Err(ControlError::Desktop(DesktopError::Backend(
                                                _,
                                            ))) => {}
                                            Err(error) => return Err(error),
                                        }
                                    }
                                    resolved_window_id = Some(chosen.id.clone());
                                }
                                FocusMatch::Ambiguous(matches) => {
                                    return Ok(ResultMsg::Failed(
                                        crate::desktop::focus::format_ambiguous(&target, &matches),
                                    ));
                                }
                                FocusMatch::None => {
                                    return Err(DesktopError::Backend(format!(
                                        "focus_window failed: no window matches \"{target}\""
                                    ))
                                    .into());
                                }
                            }
                        } else {
                            if let Some(confirmed) = self
                                .confirm_already_focused(
                                    &mut before,
                                    before_out,
                                    started_at,
                                    |obs| native::focused(obs, &target),
                                )
                                .await?
                            {
                                return Ok(confirmed);
                            }
                            id = before.observation_id;
                            self.before_native(&before, None, Some(&target)).await?;
                            self.wait(native::launch("focus_window", &target)).await?;
                            predicate = Some(OsPredicate::WindowTitleContains(target));
                        }
                        self.attempt
                            .as_ref()
                            .unwrap()
                            .mark(id, DispatchDisposition::Dispatched);
                        let receipt = Receipt {
                            observation_id: id,
                            started_at,
                            completed_at: Instant::now(),
                        };
                        (receipt, None)
                    }
                    name @ ("open_url" | "launch_app") => {
                        let resolved_target = match name {
                            #[cfg(target_os = "linux")]
                            "launch_app" if native::validate_target(name, &target).is_ok() => {
                                let pin = pin.or_else(|| self.attempt.as_ref()?.resolved.get());
                                match pin.map(|p| &p.step) {
                                    Some(ResolvedStep::LaunchApp(id)) => id,
                                    _ => &self.wait(resolve_launch_target(target.clone())).await?,
                                }
                            }
                            _ => &target,
                        };
                        self.before_native(&before, None, None).await?;
                        let dispatch = native::dispatch(self, name, resolved_target).await?;
                        self.attempt.as_ref().unwrap().mark(id, dispatch);
                        if dispatch != DispatchDisposition::Dispatched {
                            return Ok(ResultMsg::Failed(format!("Native dispatch: {dispatch:?}")));
                        }
                        let receipt = Receipt {
                            observation_id: id,
                            started_at,
                            completed_at: Instant::now(),
                        };
                        let win32 = cfg!(windows)
                            || self.desktop.capabilities().intervention.is_some_and(|cap| {
                                cap.source == InterventionSource::Win32LowLevelHook
                            });
                        if name == "launch_app" && win32 {
                            let result = native::reconcile_foreground(self, &target, receipt).await;
                            return Ok(match result {
                                Ok(evidence) => ResultMsg::Verified(evidence),
                                Err(error) => ResultMsg::AppliedUnverified {
                                    receipt,
                                    reason: format!(
                                        "Launch dispatched. Foreground unverified: {error}"
                                    ),
                                },
                            });
                        }
                        (receipt, None)
                    }
                    name if name == "click" || gate::destructive(name) => {
                        let query = if target.trim().is_empty() {
                            intent
                        } else {
                            target
                        };
                        let goal = motion::goal(Action::Click {
                            target: Target::Query(query),
                            button: MouseButton::Left,
                            count: 1,
                        })?;
                        grounded = true;
                        self.drive_fresh(&mut before, goal, pin).await?
                    }
                    _ => return Ok(ResultMsg::Failed("Unsupported semantic action".into())),
                }
            }
            Update::Ready(Action::Key { chord }) => {
                (self.apply(&before, Primitive::Key { chord }).await?, None)
            }
            Update::Ready(Action::Text(text)) => {
                (self.apply(&before, Primitive::Text(text)).await?, None)
            }
            Update::Ready(Action::Scroll {
                target: Target::Point(target),
                delta,
            }) if instant && pin.is_none() => (
                self.apply(&before, Primitive::Scroll { target, delta })
                    .await?,
                None,
            ),
            Update::Ready(action) => {
                effect = match &action {
                    Action::Click { .. } => "The requested target was clicked.",
                    Action::Drag { .. } => "The item moved to its destination.",
                    Action::Scroll { .. } => "The target scrolled.",
                    _ => "",
                }
                .into();
                grounded = true;
                self.drive_fresh(&mut before, motion::goal(action)?, pin)
                    .await?
            }
            Update::Block(_) => {
                return Ok(ResultMsg::Failed(
                    "Action block execution pending scheduler integration".into(),
                ));
            }
            _ => return Ok(ResultMsg::Failed("Unsupported action".into())),
        };
        if instant || effect.is_empty() || self.post_action == PostAction::ClientManaged {
            let grounding =
                grounded.then(|| receipt.started_at.saturating_duration_since(started_at));
            return Ok(executed(receipt, grounding));
        }
        let after = match self.after(receipt).await {
            Ok(frame) => frame,
            Err(failure) => return Ok(failure),
        };
        let observation_id = after.observation_id;
        let check = Check {
            target_roi,
            before,
            after,
            expected_effect: effect,
            predicate,
            stop_condition: None,
        };
        let verdict = if let Some(expected_id) = resolved_window_id.as_deref() {
            native::verify_focused_window_id(&check.after, expected_id)
        } else if let Some(OsPredicate::WindowTitleContains(target)) = &check.predicate
            && native::focused(&check.after, target)
        {
            Verdict::Confirmed {
                reason: "Window focused".into(),
            }
        } else {
            match self.wait(self.verify.assess(self.ctx.clone(), check)).await {
                Ok(verdict) => verdict,
                Err(error) => {
                    return Ok(ResultMsg::AppliedUnverified {
                        receipt,
                        reason: format!("Action executed. Verification failed: {error}"),
                    });
                }
            }
        };
        Ok(ResultMsg::Verified(Evidence {
            observation_id,
            verdict,
            elapsed: started_at.elapsed(),
        }))
    }
}

pub(super) fn executed(receipt: Receipt, grounding: Option<Duration>) -> ResultMsg {
    ResultMsg::Executed {
        timings: Timings {
            queued: Duration::ZERO,
            grounding,
            execution: receipt.completed_at.duration_since(receipt.started_at),
        },
        receipt,
    }
}
