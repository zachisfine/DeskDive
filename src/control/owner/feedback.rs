//! A passive observer installed only for the duration of an approved action.
use std::{
    sync::{Mutex, atomic::Ordering},
    task::{Poll, ready},
};

use crate::{
    desktop::{Capabilities, Primitive},
    models::{Input, Motor, MotorEvent, MotorGoal},
    overlay::HudTarget,
};

use super::*;

#[derive(Clone)]
pub(super) struct Feedback {
    generation_id: u64,
    motion_trail: bool,
    seq: Arc<AtomicU64>,
    token: CancellationToken,
    overlay: Arc<dyn Overlay>,
}

impl Owner {
    pub(super) fn feedback(&self) -> Feedback {
        Feedback {
            generation_id: self.status.generation_id,
            motion_trail: self.config.motion_trail,
            seq: self.hud_seq.clone(),
            token: self.token.clone(),
            overlay: self.overlay.clone(),
        }
    }
}

impl Feedback {
    pub(super) fn send(&self, kind: HudCueKind) {
        // The owner may still be draining a cancelled job before presenting
        // the next generation. Do not add feedback to the retiring HUD.
        if !self.token.is_cancelled() {
            self.overlay.feedback(HudCue {
                generation_id: self.generation_id,
                seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
                at: Instant::now(),
                kind,
            });
        }
    }
}

pub(super) struct ActionFeedback {
    desktop: Arc<dyn DesktopBackend>,
    motor: Arc<dyn Motor>,
    cues: Feedback,
    state: Arc<Mutex<ActionState>>,
}

type Point = (i32, i32);

#[derive(Clone, Copy, Default)]
struct Pointer {
    at: Option<Point>,
    pressed: Option<(MouseButton, Point)>,
}

#[derive(Default)]
struct ActionState {
    frames: VecDeque<(u64, Rect)>,
    target: Option<HudTarget>,
    streaming: bool,
    acted: bool,
    pointer: Pointer,
    click_button: Option<MouseButton>,
    drag: bool,
}

impl ActionState {
    fn remember(&mut self, observation: &Observation) {
        self.frames
            .push_back((observation.observation_id, observation.bounds));
    }

    fn bounds(&mut self, id: u64) -> Option<Rect> {
        // A continuous Motor can consume newer frames before emitting the
        // samples for this one. Retire only frames preceding the applied row.
        let index = self.frames.iter().position(|&(frame, _)| frame == id)?;
        self.frames.drain(..index);
        Some(self.frames[0].1)
    }

    fn target_at(&self, point: Point) -> HudTarget {
        self.target
            .filter(|t| t.point == point)
            .unwrap_or(HudTarget {
                point,
                bounds: None,
            })
    }
}

fn grounded(event: &MotorEvent, source: (u64, Rect)) -> Option<HudTarget> {
    let MotorEvent::Target {
        observation_id,
        point,
        bounds,
    } = event
    else {
        return None;
    };
    let (id, screen) = source;
    if *observation_id != id {
        return None;
    }
    let point = point.to_pixel(screen).ok()?;
    let bounds = bounds.filter(|r| {
        r.contains(point.0, point.1)
            && screen.contains(r.x, r.y)
            && r.width <= screen.width - screen.x.abs_diff(r.x)
            && r.height <= screen.height - screen.y.abs_diff(r.y)
    });
    Some(HudTarget { point, bounds })
}

impl ActionFeedback {
    pub(super) fn attach(work: &mut Work, cues: Feedback) {
        let mut state = ActionState::default();
        if let Some(last) = &work.last {
            state.remember(last);
        }
        let observer = Arc::new(Self {
            desktop: work.desktop.clone(),
            motor: work.motor.clone(),
            cues,
            state: Arc::new(Mutex::new(state)),
        });
        work.desktop = observer.clone();
        work.motor = observer;
    }

    fn begin(&self, id: u64, primitive: &Primitive) -> (Pointer, Option<HudCueKind>) {
        let mut state = self.state.lock().unwrap();
        let bounds = state.bounds(id);
        let pixel = |point: NormPoint| point.to_pixel(bounds?).ok();
        let mut pointer = state.pointer;
        let phase = match primitive {
            Primitive::Move { .. } if state.drag && pointer.pressed.is_some() => HudPhase::Dragging,
            Primitive::Move { .. } => HudPhase::Moving,
            Primitive::Press { .. } | Primitive::Release { .. } if state.drag => HudPhase::Dragging,
            Primitive::Click { .. } | Primitive::Press { .. } | Primitive::Release { .. } => {
                HudPhase::Clicking
            }
            Primitive::Drag { .. } => HudPhase::Dragging,
            Primitive::Scroll { .. } => HudPhase::Scrolling,
            Primitive::Key { .. } | Primitive::Text(_) => HudPhase::Typing,
        };
        self.cues.send(HudCueKind::Phase(phase));
        let mut impact = None;
        match primitive {
            Primitive::Click { point, .. } => {
                if let Some(at) = pixel(*point) {
                    self.cues.send(HudCueKind::Target(state.target_at(at)));
                    impact = Some(HudCueKind::Click { at });
                }
            }
            Primitive::Drag { from, to, .. } => {
                if let (Some(from), Some(to)) = (pixel(*from), pixel(*to)) {
                    self.cues.send(HudCueKind::Drag { from, to });
                    impact = Some(HudCueKind::Target(state.target_at(to)));
                }
            }
            Primitive::Move { point } => {
                pointer.at = pixel(*point);
                if state.drag
                    && let (Some((_, from)), Some(to)) = (pointer.pressed, pointer.at)
                    && from != to
                    && pointer.at != state.pointer.at
                {
                    self.cues.send(HudCueKind::Drag { from, to });
                }
            }
            Primitive::Press { button } => {
                if let Some(at) = pointer.at
                    && (state.drag || state.click_button == Some(*button))
                {
                    pointer.pressed = Some((*button, at));
                    self.cues.send(HudCueKind::Target(state.target_at(at)));
                }
            }
            Primitive::Release { button } => {
                if let Some((held, _)) = pointer.pressed
                    && held == *button
                    && let Some(at) = pointer.at
                {
                    pointer.pressed = None;
                    impact = Some(if state.drag {
                        HudCueKind::Target(state.target_at(at))
                    } else {
                        HudCueKind::Click { at }
                    });
                }
            }
            Primitive::Key { chord } => impact = shortcut(chord).map(HudCueKind::Shortcut),
            Primitive::Text(_) | Primitive::Scroll { .. } => {}
        }
        (pointer, impact)
    }
}

impl Motor for ActionFeedback {
    fn run(
        &self,
        ctx: Ctx,
        goal: MotorGoal,
        observations: Input<Observation>,
    ) -> Output<MotorEvent> {
        self.cues.send(HudCueKind::Phase(HudPhase::Locating));
        let source = {
            let mut state = self.state.lock().unwrap();
            state.streaming = true;
            if let MotorGoal::Click { button, .. } = goal {
                state.click_button = Some(button);
            }
            state.drag = matches!(goal, MotorGoal::Drag { .. });
            state.frames.back().copied()
        };
        let state = self.state.clone();
        let cues = self.cues.clone();
        let mut events = self.motor.run(ctx, goal, observations);
        struct StreamingGuard(Arc<Mutex<ActionState>>);
        impl Drop for StreamingGuard {
            fn drop(&mut self) {
                self.0.lock().unwrap().streaming = false;
            }
        }
        let guard = StreamingGuard(state.clone());
        futures::stream::poll_fn(move |cx| {
            let _keep_alive = &guard;
            let event = ready!(events.poll_next_unpin(cx));
            match &event {
                None | Some(Ok(MotorEvent::Finished { .. })) => {
                    state.lock().unwrap().streaming = false
                }
                Some(Ok(event)) => {
                    if let Some(target) = source.and_then(|source| grounded(event, source)) {
                        state.lock().unwrap().target = Some(target);
                        cues.send(HudCueKind::Target(target));
                    }
                }
                Some(Err(_)) => {}
            }
            Poll::Ready(event)
        })
        .boxed()
    }
}

impl DesktopBackend for ActionFeedback {
    fn preflight<'a>(
        &'a self,
        t: &'a crate::desktop::TargetBinding,
    ) -> BoxFuture<'a, crate::desktop::CheckResult> {
        self.desktop.preflight(t)
    }

    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        self.desktop.text_entry_evidence()
    }

    fn binding(&self) -> SurfaceBinding {
        self.desktop.binding()
    }
    fn check_app_exclusion(&self, source: Rect, apps: &[String]) -> crate::desktop::CheckResult {
        self.desktop.check_app_exclusion(source, apps)
    }
    fn app_coverage(&self, source: Rect, apps: &[String]) -> crate::desktop::AppCoverage {
        self.desktop.app_coverage(source, apps)
    }

    fn window_identity(&self, frame: &Observation) -> Option<crate::desktop::WindowIdentity> {
        self.desktop.window_identity(frame)
    }
    fn hit_window(
        &self,
        point: (i32, i32),
        foreground: &crate::desktop::WindowIdentity,
    ) -> Option<crate::desktop::WindowIdentity> {
        self.desktop.hit_window(point, foreground)
    }
    fn window_geometry(&self, id: u64) -> Option<crate::desktop::WindowGeometry> {
        self.desktop.window_geometry(id)
    }

    fn open_url<'a>(
        &'a self,
        url: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<DispatchDisposition, DesktopError>> {
        self.desktop.open_url(url, cancel)
    }

    fn source_revision(&self, id: u64) -> u64 {
        self.desktop.source_revision(id)
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            {
                let state = self.state.lock().unwrap();
                if state.acted && !state.streaming {
                    self.cues.send(HudCueKind::Phase(HudPhase::Checking));
                }
            }
            let observation = self.desktop.observe(request).await?;
            self.state.lock().unwrap().remember(&observation);
            Ok(observation)
        })
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.apply_paced(id, primitive, Default::default(), token)
    }

    fn apply_paced(
        &self,
        id: u64,
        primitive: Primitive,
        pacing: crate::control::ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        Box::pin(async move {
            let (pointer, impact) = self.begin(id, &primitive);
            let sampled =
                matches!(primitive, Primitive::Move { .. }) && self.state.lock().unwrap().streaming;
            let glide = !sampled
                && matches!(
                    primitive,
                    Primitive::Move { .. }
                        | Primitive::Click { .. }
                        | Primitive::Drag { .. }
                        | Primitive::Scroll { .. }
                );
            let action = self.desktop.apply_paced(id, primitive, pacing, token);
            let receipt = if !glide || !self.cues.motion_trail {
                action.await?
            } else {
                let cues = self.cues.clone();
                <dyn DesktopBackend>::with_motion_feedback(
                    move |at| cues.send(HudCueKind::Pointer { at }),
                    action,
                )
                .await?
            };
            if receipt.observation_id == id {
                let mut state = self.state.lock().unwrap();
                state.acted = true;
                state.pointer = pointer;
                drop(state);
                if sampled
                    && self.cues.motion_trail
                    && let Some(at) = pointer.at
                {
                    self.cues.send(HudCueKind::Pointer { at });
                }
                if let Some(cue) = impact {
                    self.cues.send(cue);
                }
            }
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.desktop.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.desktop.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.desktop.capabilities()
    }

    fn paste_chord(&self) -> Vec<String> {
        self.desktop.paste_chord()
    }

    fn capture_backend(&self) -> Option<&'static str> {
        self.desktop.capture_backend()
    }

    fn list_windows(
        &self,
    ) -> BoxFuture<'_, Result<Option<Vec<crate::desktop::FocusCandidate>>, DesktopError>> {
        self.desktop.list_windows()
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        self.desktop.focus_window_by_id(id)
    }
}

// Never echo a run of printable keys, even if it was submitted as a chord.
fn shortcut(chord: &[String]) -> Option<String> {
    let (key, modifiers) = chord.split_last()?;
    let mut accelerator = false;
    for modifier in modifiers {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "alt" | "option" | "meta" | "super" | "win" | "cmd"
            | "command" => accelerator = true,
            "shift" | "fn" => {}
            _ => return None,
        }
    }
    let name = key.to_ascii_lowercase();
    let named = matches!(
        name.as_str(),
        "enter"
            | "return"
            | "tab"
            | "esc"
            | "escape"
            | "space"
            | "backspace"
            | "delete"
            | "del"
            | "insert"
            | "home"
            | "end"
            | "pageup"
            | "page_up"
            | "pagedown"
            | "page_down"
            | "left"
            | "right"
            | "up"
            | "down"
            | "arrowleft"
            | "arrowright"
            | "arrowup"
            | "arrowdown"
    ) || matches!(
        name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()),
        Some(1..=24)
    );
    (named || (accelerator && name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric()))
        .then(|| chord.join("+"))
}
