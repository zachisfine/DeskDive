//! Native drivers speak physical pixels. This module owns observation identity,
//! serialization of primitives, and the lifetime of synthetic inputs.

use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicI32, AtomicU64, Ordering},
    },
    time::Duration,
};

use super::*;
use crate::control::ActionPacing;

// Scope the observer to this action future, including its intermediate glide samples.
tokio::task_local! {
    // Trajectory rows already carry their own deadlines and interpolation.
    static SAMPLED: ();
    // Carry the resolved anchor through wrappers without changing legacy Primitive wire shapes.
    static EDGE: (TargetBinding,Instant,Arc<std::sync::atomic::AtomicBool>);
    // Carry the native identity through DesktopBackend wrappers for one probe.
    static ENTRY_WINDOW: std::cell::OnceCell<Option<WindowIdentity>>;
    static MOTION: Box<dyn Fn((i32, i32)) + Send + Sync>;
}

impl TextEntryEvidence {
    pub(crate) async fn with_probe<T>(probe: impl Future<Output = T>) -> T {
        ENTRY_WINDOW.scope(Default::default(), probe).await
    }

    pub(super) fn sampled_in(self, window: Option<WindowIdentity>) -> Self {
        let _ = ENTRY_WINDOW.try_with(|slot| slot.set(window));
        self
    }

    pub(crate) fn sampled_window(fallback: Option<WindowIdentity>) -> Option<WindowIdentity> {
        ENTRY_WINDOW
            .try_with(|slot| slot.get().cloned())
            .ok()
            .flatten()
            .unwrap_or(fallback)
    }
}

impl dyn DesktopBackend {
    pub(crate) async fn with_target<T>(
        target: TargetBinding,
        deadline: Instant,
        dispatched: Arc<std::sync::atomic::AtomicBool>,
        action: impl Future<Output = T>,
    ) -> T {
        EDGE.scope((target, deadline, dispatched), action).await
    }

    pub(crate) fn sample_timing() -> bool {
        SAMPLED.try_with(|_| ()).is_ok()
    }

    pub(crate) async fn with_sample_timing<T>(playback: impl Future<Output = T>) -> T {
        SAMPLED.scope((), playback).await
    }

    pub(crate) async fn with_motion_feedback<T>(
        send: impl Fn((i32, i32)) + Send + Sync + 'static,
        action: impl Future<Output = T>,
    ) -> T {
        MOTION.scope(Box::new(send), action).await
    }
}

const HISTORY_LEN: usize = 16;
/// Maximum RGBA allocation retained by one backend, excluding caller-owned frames.
pub const FRAME_HISTORY_BYTES: usize = 64 * 1024 * 1024;

struct Slot {
    meta: ObservationMeta,
    frame: Option<Arc<RgbaImage>>,
    active_window: Option<WindowInfo>,
    identity: Option<WindowIdentity>,
    geometry: Option<WindowGeometry>,
    pointer: Option<PointerState>,
}

pub(super) trait Driver: Clone + Send + Sync + 'static {
    fn core(&self) -> &DesktopCore;
    /// Opt in only when exact physical strokes can be released after a layout change.
    fn supports_bounded_hold(&self) -> bool {
        false
    }
    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError>;
    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError>;
    fn probe_app_exclusion(&self, _source: Rect, _excluded_apps: &[String]) -> AppCoverage {
        AppCoverage::Uncertain
    }
    fn preflight_target<'a>(&'a self, _target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        Box::pin(std::future::ready(CheckResult::Unavailable))
    }
    fn active_window(
        &self,
        apps: &[String],
    ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError>;
    fn hit_test(
        &self,
        _anchor: (i32, i32),
        _foreground: &WindowIdentity,
    ) -> Option<WindowIdentity> {
        None
    }
    /// Optional DWM metadata for the exact window sampled at capture.
    fn visible_frame_bounds(&self, _window: &WindowInfo) -> Option<Rect> {
        None
    }
    fn dispatch_url<'a>(
        &'a self,
        _url: &'a str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<crate::control::DispatchDisposition, DesktopError>> {
        Box::pin(async {
            Err(DesktopError::Unavailable(
                "Native URL dispatch unavailable".into(),
            ))
        })
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError>;
    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError>;
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError>;
    fn button_at(
        &self,
        button: MouseButton,
        pressed: bool,
        _point: (i32, i32),
    ) -> Result<(), DesktopError> {
        self.button(button, pressed)
    }
    fn click_count(&self, _count: u8) {}
    fn wheel(&self, delta: i32) -> Result<(), DesktopError>;
    fn before_key_down(
        &self,
        _key: &str,
        _held: &[String],
        _token: &CancellationToken,
        _interrupted: &CancellationToken,
    ) -> impl Future<Output = Result<(), DesktopError>> + Send {
        async { Ok(()) }
    }
    /// Resolve only on down. Keep `PressedKeys<NativeStroke>` in driver state
    /// shared across clones. Replay saved keycodes and modifier transitions
    /// on up, even if the layout has changed or a previous rollback failed.
    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError>;
    fn paste_chord(&self) -> Vec<String> {
        ctrl_v()
    }
    /// Return PressedKeys::held after a failed down so DesktopCore retains
    /// residual strokes for ReleasePending and unconditional release retries.
    fn key_needs_release(&self, _key: &str) -> bool {
        false
    }
    fn button_needs_release(&self, _button: MouseButton) -> bool {
        false
    }
    fn type_text(&self, text: &str) -> impl Future<Output = Result<(), DesktopError>> + Send;
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>>;
    fn review_scroll_owner(&self, _event: &InputEvent) -> Option<u64> {
        None
    }
    fn text_entry_evidence(
        &self,
    ) -> impl Future<Output = Result<TextEntryEvidence, DesktopError>> + Send {
        async { Ok(TextEntryEvidence::Unavailable) }
    }
    fn caps(&self) -> Capabilities;
    fn capture_backend(&self) -> Option<&'static str> {
        None
    }
    fn list_windows(
        &self,
    ) -> impl Future<Output = Result<Option<Vec<FocusCandidate>>, DesktopError>> + Send {
        async { Ok(None) }
    }
    fn focus_window_by_id(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<bool, DesktopError>> + Send {
        async { Ok(false) }
    }
    fn record(&self, _primitive: Primitive) {}
}

pub(super) async fn type_chars(
    text: &str,
    mut send: impl FnMut(char) -> Result<(), DesktopError>,
) -> Result<(), DesktopError> {
    for ch in text.chars() {
        send(ch)?;
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct DesktopCore {
    history: Mutex<VecDeque<Slot>>,
    exclusions: std::sync::OnceLock<Vec<String>>,
    sequence: AtomicU64,
    actions: tokio::sync::Mutex<()>,
    interrupt: Mutex<CancellationToken>,
    held: Mutex<Vec<Held>>,
    scroll: AtomicI32,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Held {
    Button(MouseButton),
    Key(String),
}

impl Held {
    fn send(&self, driver: &impl Driver, down: bool) -> Result<(), DesktopError> {
        match self {
            Self::Button(b) => driver.button(*b, down),
            Self::Key(k) => driver.key(k, down),
        }
    }
}

impl DesktopCore {
    pub(super) fn wheel(&self, delta: i32) {
        self.scroll.fetch_add(delta, Ordering::Relaxed);
    }

    pub(super) fn observations(&self) -> Vec<Observation> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .filter_map(|slot| {
                Some(Observation {
                    observation_id: slot.meta.observation_id,
                    captured_at: slot.meta.captured_at,
                    bounds: slot.meta.bounds,
                    frame: slot.frame.clone()?,
                    monitors: slot.meta.monitors.clone(),
                    active_window: slot.active_window.clone(),
                    pointer: slot.pointer,
                })
            })
            .collect()
    }

    pub(super) fn metadata(&self) -> Vec<ObservationMeta> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .map(|slot| slot.meta.clone())
            .collect()
    }

    pub(super) fn held(&self) -> Vec<Held> {
        self.held.lock().unwrap().clone()
    }

    fn release(&self, driver: &impl Driver) -> Result<(), DesktopError> {
        let mut held = self.held.lock().unwrap();
        let mut error = None;
        // Release in reverse press order. A failed release must not strand the
        // other inputs, and stays tracked for a subsequent release attempt.
        for i in (0..held.len()).rev() {
            match held[i].send(driver, false) {
                Ok(()) => {
                    held.remove(i);
                }
                Err(e) => error = Some(e),
            }
        }
        driver.click_count(0);
        error.map_or(Ok(()), Err)
    }

    fn resolve(&self, id: u64, monitors: &[MonitorInfo]) -> Result<Rect, DesktopError> {
        let mut history = self.history.lock().unwrap();
        history.retain(|o| o.meta.monitors == monitors);
        history
            .iter()
            .find(|o| o.meta.observation_id == id)
            .map(|o| o.meta.bounds)
            .ok_or(DesktopError::StaleObservation(id))
    }
}

fn observe(driver: &impl Driver, request: CaptureRequest) -> Result<Observation, DesktopError> {
    observe_inner(driver, request, true)
}

fn observe_inner(
    driver: &impl Driver,
    request: CaptureRequest,
    publish: bool,
) -> Result<Observation, DesktopError> {
    let monitors = driver.monitors()?;
    let bounds = CoordinateMapper::new(monitors.clone())?.bounds(request.monitor_id.as_deref())?;
    let (w, h) = request.max_size.unwrap_or((bounds.width, bounds.height));
    if w == 0 || h == 0 {
        return Err(DesktopError::InvalidInput(format!("max_size {w}x{h}")));
    }

    let apps = driver
        .core()
        .exclusions
        .get()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let coverage = || {
        if driver.app_coverage(bounds, apps) != AppCoverage::Covered {
            return Err(DesktopError::Unavailable(
                "App exclusion coverage failed".into(),
            ));
        }
        Ok(())
    };
    coverage()?;
    let frame = driver.capture(bounds)?;
    let captured_at = Instant::now();
    let (active_window, identity) = driver
        .active_window(apps)?
        .filter(|(w, _)| !semantic::app_excluded(apps, || w.app.as_deref()))
        .unzip();
    if frame.dimensions() != (bounds.width, bounds.height) || monitors != driver.monitors()? {
        return Err(DesktopError::Backend("capture geometry".into()));
    }
    let pointer = driver.pointer()?.and_then(|(x, y, left, right)| {
        Some(PointerState {
            point: NormPoint::from_pixel(bounds, x, y).ok()?,
            left,
            right,
            scroll: if publish {
                driver.core().scroll.swap(0, Ordering::Relaxed)
            } else {
                driver.core().scroll.load(Ordering::Relaxed)
            },
        })
    });
    let frame = if frame.width() > w || frame.height() > h {
        let scale =
            (f64::from(w) / f64::from(frame.width())).min(f64::from(h) / f64::from(frame.height()));
        let scaled = |n| (f64::from(n) * scale).round().max(1.0) as u32;
        image::imageops::resize(
            &frame,
            scaled(frame.width()),
            scaled(frame.height()),
            image::imageops::FilterType::Triangle,
        )
    } else {
        frame
    };
    let geometry = active_window.as_ref().and_then(|window| {
        Some(WindowGeometry {
            outer_bounds: window.bounds?,
            visible_frame_bounds: publish
                .then(|| driver.visible_frame_bounds(window))
                .flatten(),
        })
    });
    coverage()?;
    if !publish {
        return Ok(Observation {
            observation_id: 0,
            captured_at,
            bounds,
            frame: Arc::new(frame),
            monitors,
            active_window,
            pointer,
        });
    }
    let core = driver.core();
    let mut history = core.history.lock().unwrap();
    let obs = Observation {
        observation_id: core.sequence.fetch_add(1, Ordering::Relaxed) + 1,
        captured_at,
        bounds,
        frame: Arc::new(frame),
        monitors,
        active_window,
        pointer,
    };
    history.retain(|o| o.meta.monitors == obs.monitors);
    if history.len() == HISTORY_LEN {
        history.pop_front();
    }
    // Reserve the new allocation first. Count Vec capacity, including any
    // unused space in native buffers, and drop old Arcs before insertion.
    let bytes = obs.frame.as_raw().capacity();
    let cache = bytes <= FRAME_HISTORY_BYTES;
    let mut free = if cache {
        FRAME_HISTORY_BYTES - bytes
    } else {
        FRAME_HISTORY_BYTES
    };
    for slot in history.iter_mut().rev() {
        if let Some(frame) = &slot.frame {
            if let Some(left) = free.checked_sub(frame.as_raw().capacity()) {
                free = left;
            } else {
                slot.frame = None;
                free = 0;
            }
        }
    }
    history.push_back(Slot {
        meta: ObservationMeta {
            observation_id: obs.observation_id,
            captured_at,
            bounds,
            frame_size: obs.frame.dimensions(),
            monitor_id: request.monitor_id,
            monitors: obs.monitors.clone(),
        },
        frame: cache.then(|| obs.frame.clone()),
        active_window: obs.active_window.clone(),
        identity,
        geometry,
        pointer: obs.pointer,
    });
    Ok(obs)
}

/// Drop runs on task abort too, including while a drag is asleep between samples.
struct Action<'a, D: Driver> {
    driver: &'a D,
    token: CancellationToken,
    interrupted: CancellationToken,
    armed: bool,
    pacing: ActionPacing,
}

impl<D: Driver> Drop for Action<'_, D> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.driver.core().release(self.driver);
        }
    }
}

impl<D: Driver> Action<'_, D> {
    fn check(&self) -> Result<(), DesktopError> {
        if self.token.is_cancelled() || self.interrupted.is_cancelled() {
            Err(DesktopError::Cancelled)
        } else {
            Ok(())
        }
    }

    async fn preflight(&self) -> Result<(), DesktopError> {
        let Ok((pin, deadline, _)) = EDGE.try_with(Clone::clone) else {
            return self.check();
        };
        self.check()?;
        let check = self.driver.preflight_target(&pin).await;
        self.check()?;
        if Instant::now() >= deadline {
            return Err(DesktopError::Cancelled);
        }
        match check {
            CheckResult::Matched => Ok(()),
            CheckResult::Changed => Err(DesktopError::Preflight(
                crate::control::RefusalCode::StaleTarget,
            )),
            CheckResult::Unavailable => Err(DesktopError::Preflight(
                crate::control::RefusalCode::PreflightUnavailable,
            )),
        }
    }

    fn dispatched(&self) {
        let _ = EDGE.try_with(|(_, _, sent)| sent.store(true, Ordering::Relaxed));
    }

    fn set(&self, input: Held, pressed: bool) -> Result<(), DesktopError> {
        self.set_at(input, pressed, None)
    }

    fn set_at(
        &self,
        input: Held,
        pressed: bool,
        point: Option<(i32, i32)>,
    ) -> Result<(), DesktopError> {
        let send = || match (&input, point) {
            (Held::Button(button), Some(point)) => self.driver.button_at(*button, pressed, point),
            _ => input.send(self.driver, pressed),
        };
        let mut held = self.driver.core().held.lock().unwrap();
        self.check()?;
        if pressed {
            if held.contains(&input) {
                return Err(DesktopError::InvalidInput(format!("duplicate {input:?}")));
            }
            held.push(input.clone());
            drop(held);
            let result = send();
            let needs_release = result.is_ok()
                || match &input {
                    Held::Key(key) => self.driver.key_needs_release(key),
                    Held::Button(button) => self.driver.button_needs_release(*button),
                };
            if needs_release {
                self.dispatched();
            }
            let mut held = self.driver.core().held.lock().unwrap();
            if !needs_release {
                held.retain(|v| v != &input);
            } else if self.check().is_err() && !held.contains(&input) {
                // Release raced a down call. Compensate even if the first up succeeded.
                held.push(input);
            }
            result?;
        } else {
            send()?;
            held.retain(|v| v != &input);
        }
        Ok(())
    }

    fn resolve_current(&self, id: u64) -> Result<Rect, DesktopError> {
        self.driver.core().resolve(id, &self.driver.monitors()?)
    }

    fn motion(&self, point: (i32, i32)) -> Result<(), DesktopError> {
        self.check()?;
        self.driver.move_to(point.0, point.1)?;
        crate::models::motor::telemetry::record_first_motion();
        let _ = MOTION.try_with(|send| send(point));
        Ok(())
    }

    async fn wait_until(&self, deadline: Instant) -> Result<(), DesktopError> {
        tokio::select! {
            biased;
            _ = self.token.cancelled() => Err(DesktopError::Cancelled),
            _ = self.interrupted.cancelled() => Err(DesktopError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Ok(()),
        }
    }

    async fn glide_to(
        &self,
        id: u64,
        target: (i32, i32),
        monitors: &[MonitorInfo],
    ) -> Result<(), DesktopError> {
        let Some((x, y, ..)) = self.driver.pointer()? else {
            return self.motion(target);
        };
        if (x, y) == target {
            return Ok(());
        }
        let dx = f64::from(target.0) - f64::from(x);
        let dy = f64::from(target.1) - f64::from(y);
        if dx.hypot(dy) <= 3.0 {
            return self.motion(target);
        }
        self.travel(id, (x, y), target, monitors).await
    }

    async fn travel(
        &self,
        id: u64,
        from: (i32, i32),
        to: (i32, i32),
        monitors: &[MonitorInfo],
    ) -> Result<(), DesktopError> {
        if from == to {
            return Ok(());
        }
        let dx = f64::from(to.0) - f64::from(from.0);
        let dy = f64::from(to.1) - f64::from(from.1);
        let duration_ms = (90.0 + 0.20 * dx.hypot(dy)).clamp(90.0, 220.0).round() as u64;
        let duration_ms = match self.pacing {
            ActionPacing::Calm => duration_ms * 3 / 2,
            ActionPacing::Standard => duration_ms,
            ActionPacing::Fast => duration_ms / 3,
        };
        let steps = (duration_ms * 60).div_ceil(1000).max(1);
        let started = Instant::now();
        let mut last = from;
        for i in 1..=steps {
            // Anchor every sample to the start so a slow backend never accumulates delay.
            let nanos = u128::from(duration_ms) * 1_000_000 * u128::from(i) / u128::from(steps);
            let deadline = started + Duration::from_nanos(nanos as u64);
            if i < steps && Instant::now() > deadline {
                continue;
            }
            self.wait_until(deadline).await?;
            if i == steps {
                break;
            }

            let t = i as f64 / steps as f64;
            let eased = match self.pacing {
                ActionPacing::Calm => t * t * (3.0 - 2.0 * t),
                ActionPacing::Standard | ActionPacing::Fast => 1.0 - (1.0 - t).powi(2),
            };
            let point = (
                (f64::from(from.0) + dx * eased).round() as i32,
                (f64::from(from.1) + dy * eased).round() as i32,
            );
            if point == last || point == to {
                continue;
            }
            if !monitors.is_empty() && !monitors.iter().any(|m| m.bounds.contains(point.0, point.1))
            {
                continue;
            }
            self.motion(point)?;
            last = point;
        }
        // The display layout may have changed while this action was asleep.
        self.resolve_current(id)?;
        self.motion(to)
    }

    async fn run(&self, id: u64, p: &Primitive) -> Result<(), DesktopError> {
        self.check()?;
        let monitors = self.driver.monitors()?;
        let bounds = self.driver.core().resolve(id, &monitors)?;
        let target_pixel = |point: NormPoint| {
            let (x, y) = point.to_pixel(bounds)?;
            if !monitors.iter().any(|monitor| monitor.bounds.contains(x, y)) {
                return Err(DesktopError::InvalidInput(
                    "Target outside active displays".into(),
                ));
            }
            Ok((x, y))
        };
        let sampled = SAMPLED.try_with(|_| ()).is_ok();
        match p {
            Primitive::Move { point } => {
                let target = target_pixel(*point)?;
                if sampled {
                    self.motion(target)?;
                } else {
                    self.glide_to(id, target, &monitors).await?;
                }
            }
            Primitive::Press { button } => {
                self.preflight().await?;
                self.set(Held::Button(*button), true)?;
            }
            Primitive::Release { button } => self.set(Held::Button(*button), false)?,
            Primitive::Click {
                point,
                button,
                count,
            } => {
                if *count == 0 {
                    return Err(DesktopError::InvalidInput("count=0".into()));
                }
                let target = target_pixel(*point)?;
                self.glide_to(id, target, &monitors).await?;
                tokio::task::yield_now().await;
                let (hover, hold) = match self.pacing {
                    ActionPacing::Calm => (300, 32),
                    ActionPacing::Standard => (24, 16),
                    ActionPacing::Fast => (4, 4),
                };
                let mut next_press = Instant::now() + Duration::from_millis(hover);
                for i in 1..=*count {
                    self.wait_until(next_press).await?;
                    self.resolve_current(id)?;
                    if self.pacing == ActionPacing::Calm
                        && !self.driver.pointer()?.is_some_and(|(x, y, ..)| {
                            f64::from(x.abs_diff(target.0)).hypot(f64::from(y.abs_diff(target.1)))
                                < 3.0
                        })
                    {
                        return Err(DesktopError::Cancelled);
                    }
                    self.preflight().await?;
                    self.driver.click_count(i);
                    self.set(Held::Button(*button), true)?;
                    let pressed = Instant::now();
                    next_press = pressed + Duration::from_millis(50);
                    self.wait_until(pressed + Duration::from_millis(hold))
                        .await?;
                    self.set(Held::Button(*button), false)?;
                }
                self.driver.click_count(0);
            }
            Primitive::Drag { from, to, button } => {
                let from = target_pixel(*from)?;
                let to = target_pixel(*to)?;
                self.glide_to(id, from, &monitors).await?;
                self.preflight().await?;
                self.set_at(Held::Button(*button), true, Some(from))?;
                self.travel(id, from, to, &monitors).await?;
                self.set_at(Held::Button(*button), false, Some(to))?;
            }
            Primitive::Scroll { target, delta } => {
                let target = target_pixel(*target)?;
                if !sampled {
                    self.glide_to(id, target, &monitors).await?;
                }
                tokio::task::yield_now().await;
                self.check()?;
                self.resolve_current(id)?;
                for i in 0..delta.unsigned_abs() {
                    if i > 0 {
                        self.wait_until(Instant::now() + Duration::from_millis(12))
                            .await?;
                        self.resolve_current(id)?;
                    }
                    self.preflight().await?;
                    self.driver.wheel(delta.signum())?;
                    self.dispatched();
                    self.driver.core().wheel(delta.signum());
                }
            }
            Primitive::Key { chord } => {
                if chord.is_empty() || chord.iter().any(String::is_empty) {
                    return Err(DesktopError::InvalidInput("chord".into()));
                }
                for (index, key) in chord.iter().enumerate() {
                    // Earlier keys can move focus. Probe outside the held-input lock.
                    self.driver
                        .before_key_down(key, &chord[..index], &self.token, &self.interrupted)
                        .await?;
                    self.preflight().await?;
                    self.set(Held::Key(key.clone()), true)?;
                    tokio::task::yield_now().await;
                }
                for key in chord.iter().rev() {
                    self.set(Held::Key(key.clone()), false)?;
                }
            }
            Primitive::Text(text) => {
                self.preflight().await?;
                tokio::select! {
                    biased;
                    _ = self.token.cancelled() => return Err(DesktopError::Cancelled),
                    _ = self.interrupted.cancelled() => return Err(DesktopError::Cancelled),
                    result = self.driver.type_text(text) => result?,
                }
            }
        }
        self.check()
    }
}

impl<D: Driver> DesktopBackend for D {
    fn supports_hold(&self) -> bool {
        let caps = self.caps();
        self.supports_bounded_hold()
            && caps.input_injection
            && caps.physical_input_monitoring
            && caps.intervention.is_some()
    }

    fn press_group(
        &self,
        inputs: crate::control::HeldGroup,
        target: TargetBinding,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DesktopError>> {
        if !self.supports_hold() {
            return Box::pin(async { Err(DesktopError::Unavailable("Hold unavailable".into())) });
        }
        let driver = self.clone();
        let interrupted = self.core().interrupt.lock().unwrap().clone();
        Box::pin(async move {
            let _serial = self.core().actions.lock().await;
            for edge in inputs.edges() {
                if token.is_cancelled() || interrupted.is_cancelled() {
                    return Err(DesktopError::Cancelled);
                }
                let key = match &edge {
                    crate::control::HeldInput::Key(k) => Some(k.clone()),
                    crate::control::HeldInput::Modifier(m) => Some(m.name().into()),
                    _ => None,
                };
                let input = if let Some(key) = key {
                    let held = driver
                        .core()
                        .held()
                        .into_iter()
                        .filter_map(|item| match item {
                            Held::Key(k) => Some(k),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    driver
                        .before_key_down(&key, &held, &token, &interrupted)
                        .await?;
                    Held::Key(key)
                } else if let crate::control::HeldInput::Button(button) = edge {
                    let (x, y) = target.anchor.ok_or(DesktopError::StaleObservation(0))?;
                    driver.move_to(x, y)?;
                    Held::Button(button)
                } else {
                    unreachable!()
                };
                if driver.preflight_target(&target).await != CheckResult::Matched {
                    return Err(DesktopError::Preflight(
                        crate::control::RefusalCode::StaleTarget,
                    ));
                }
                let action = Action {
                    driver: &driver,
                    token: token.clone(),
                    interrupted: interrupted.clone(),
                    armed: false,
                    pacing: ActionPacing::Standard,
                };
                action.set_at(input, true, target.anchor)?;
            }
            Ok(())
        })
    }

    fn held_inputs(&self) -> Option<crate::control::HeldInputs> {
        use crate::control::{HeldInput, HeldInputState, HeldInputs};
        let mut result = HeldInputs::default();
        for item in self.core().held() {
            result.state = HeldInputState::ReleasePending;
            result.unresolved.push(match item {
                Held::Key(k) => HeldInput::Key(k),
                Held::Button(b) => HeldInput::Button(b),
            });
        }
        Some(result)
    }

    fn configure_exclusions(&self, apps: &[String]) -> Result<(), DesktopError> {
        if !apps.is_empty() && self.core().exclusions.get_or_init(|| apps.to_vec()) != apps {
            return Err(DesktopError::Unavailable(
                "Desktop already bound to another privacy policy".into(),
            ));
        }
        Ok(())
    }

    fn app_coverage(&self, source: Rect, excluded_apps: &[String]) -> AppCoverage {
        if excluded_apps.is_empty() {
            AppCoverage::Covered
        } else {
            self.probe_app_exclusion(source, excluded_apps)
        }
    }

    fn window_identity(&self, frame: &Observation) -> Option<WindowIdentity> {
        self.core()
            .history
            .lock()
            .unwrap()
            .iter()
            .find(|slot| slot.meta.observation_id == frame.observation_id)?
            .identity
            .clone()
    }

    fn hit_window(
        &self,
        anchor: (i32, i32),
        foreground: &WindowIdentity,
    ) -> Option<WindowIdentity> {
        self.hit_test(anchor, foreground)
    }

    fn window_geometry(&self, observation_id: u64) -> Option<WindowGeometry> {
        self.core()
            .history
            .lock()
            .unwrap()
            .iter()
            .find(|slot| slot.meta.observation_id == observation_id)?
            .geometry
    }

    fn open_url<'a>(
        &'a self,
        url: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<crate::control::DispatchDisposition, DesktopError>> {
        self.dispatch_url(url, cancel)
    }

    fn preflight<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        self.preflight_target(target)
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || observe(&driver, request))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let driver = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || observe_inner(&driver, request, false))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?
        })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.apply_paced(observation_id, primitive, ActionPacing::Standard, token)
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let core = self.core();
        let interrupted = core.interrupt.lock().unwrap().clone();
        Box::pin(async move {
            let _serial = core.actions.lock().await;
            let started_at = Instant::now();
            let mut action = Action {
                driver: self,
                token,
                interrupted,
                armed: true,
                pacing,
            };
            let result = action.run(observation_id, &primitive).await;
            action.armed = false;
            if let Err(e) = result {
                core.release(self)?;
                return Err(e);
            }
            self.record(primitive);
            Ok(Receipt {
                observation_id,
                started_at,
                completed_at: Instant::now(),
            })
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.input_events()
    }

    fn review_scroll_owner(&self, event: &InputEvent) -> Option<u64> {
        Driver::review_scroll_owner(self, event)
    }

    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        Box::pin(Driver::text_entry_evidence(self))
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async move {
            std::mem::take(&mut *self.core().interrupt.lock().unwrap()).cancel();
            self.core().release(self)
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.caps()
    }

    fn paste_chord(&self) -> Vec<String> {
        Driver::paste_chord(self)
    }

    fn capture_backend(&self) -> Option<&'static str> {
        Driver::capture_backend(self)
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        Box::pin(async move {
            let mut windows = Driver::list_windows(self).await?;
            if let (Some(apps), Some(list)) = (self.core().exclusions.get(), &mut windows) {
                list.retain(|w| !w.excluded(apps));
            }
            Ok(windows)
        })
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        let id = id.to_owned();
        Box::pin(async move { Driver::focus_window_by_id(self, &id).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn only_physical_non_repeat_f8_edges_change_the_latch() {
        use InputSource::*;
        let mut f8 = PhysicalF8::default();
        assert_eq!(f8.edge(Synthetic, true, false), None);
        assert_eq!(f8.edge(Physical, true, true), None);
        for pressed in [true, false] {
            assert_eq!(
                f8.edge(Physical, pressed, false),
                Some(InputKind::Key {
                    key: "F8".into(),
                    pressed
                })
            );
            assert_eq!(f8.edge(Physical, pressed, false), None);
            assert_eq!(f8.edge(ExternalInjected, !pressed, false), None);
            assert_eq!(f8.edge(Physical, !pressed, true), None);
        }
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    #[test]
    fn wayland_requires_independent_native_proofs() {
        let mut proof = WaylandEvidence {
            compositor_authorized: true,
            pointer_verified: true,
            release_verified: true,
            live_takeover: Some(InterventionCapability {
                source: InterventionSource::XInput2,
                relinquishment_bound: Duration::from_millis(100),
            }),
            ..Default::default()
        };
        assert!(!proof.capabilities(true).input_injection);
        proof.live_takeover.as_mut().unwrap().source = InterventionSource::Evdev;
        assert!(!proof.capabilities(false).input_injection);
        assert!(proof.capabilities(true).input_injection);
        assert!(!proof.supports_hold(true));
        assert!(!proof.supports_confirmation(true));
    }

    #[test]
    fn empty_exclusion_skips_probe_and_unknown_coverage_fails_closed() {
        let driver = FakeDesktop::new();
        let source = driver.monitors().unwrap()[0].bounds;
        assert_eq!(
            driver.check_app_exclusion(source, &[]),
            CheckResult::Matched
        );
        assert_eq!(
            driver.check_app_exclusion(source, &["private".into()]),
            CheckResult::Unavailable
        );
    }

    #[derive(Clone, Default)]
    struct PartialPress {
        desktop: FakeDesktop,
        modifier_down: Arc<AtomicBool>,
        can_release: Arc<AtomicBool>,
    }

    impl Driver for PartialPress {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(
            &self,
            _: &[String],
        ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
            Ok(None)
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            Ok(None)
        }
        fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn button(&self, _: MouseButton, _: bool) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn wheel(&self, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
            assert_eq!(key, "!");
            if pressed {
                // Shift succeeded, then the symbol and the rollback both failed.
                self.modifier_down.store(true, Ordering::Relaxed);
            } else if self.can_release.load(Ordering::Relaxed) {
                assert!(
                    self.modifier_down.swap(false, Ordering::Relaxed),
                    "released twice"
                );
                return Ok(());
            }
            Err(DesktopError::Backend("partial chord".into()))
        }
        fn key_needs_release(&self, _: &str) -> bool {
            self.modifier_down.load(Ordering::Relaxed)
        }
        async fn type_text(&self, _: &str) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            unreachable!()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test]
    async fn release_all_retries_residual_strokes_after_a_failed_press_and_rollback() {
        let driver = PartialPress::default();
        assert!(!driver.supports_hold());
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let chord = Primitive::Key {
            chord: vec!["!".into()],
        };
        assert!(
            driver
                .apply(frame.observation_id, chord, CancellationToken::new())
                .await
                .is_err()
        );
        assert!(driver.modifier_down.load(Ordering::Relaxed));
        assert_eq!(
            driver.held_inputs().unwrap().state,
            crate::control::HeldInputState::ReleasePending
        );
        assert!(driver.release_all_inputs().await.is_err());
        driver.can_release.store(true, Ordering::Relaxed);
        driver.release_all_inputs().await.unwrap();
        assert!(!driver.modifier_down.load(Ordering::Relaxed));
        assert!(driver.held_inputs().unwrap().clear());
        driver.release_all_inputs().await.unwrap();
    }

    type ButtonEvent = (&'static str, MouseButton, bool, Option<(i32, i32)>);

    #[derive(Clone, Default)]
    struct RecordedDrag {
        desktop: FakeDesktop,
        events: Arc<Mutex<Vec<ButtonEvent>>>,
    }

    impl Driver for RecordedDrag {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(
            &self,
            _: &[String],
        ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
            Ok(None)
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            Ok(None)
        }
        fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
            Ok(())
        }
        fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
            self.events
                .lock()
                .unwrap()
                .push(("button", button, pressed, None));
            Ok(())
        }
        fn button_at(
            &self,
            button: MouseButton,
            pressed: bool,
            point: (i32, i32),
        ) -> Result<(), DesktopError> {
            self.events
                .lock()
                .unwrap()
                .push(("button_at", button, pressed, Some(point)));
            Ok(())
        }
        fn wheel(&self, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn key(&self, _: &str, _: bool) -> Result<(), DesktopError> {
            unreachable!()
        }
        async fn type_text(&self, _: &str) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            unreachable!()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test]
    async fn drag_posts_button_down_and_up_at_the_resolved_endpoints() {
        let driver = RecordedDrag::default();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let from = (120, 80);
        let to = (420, 260);
        let drag = Primitive::Drag {
            from: NormPoint {
                x: from.0 as f64 / frame.bounds.width as f64,
                y: from.1 as f64 / frame.bounds.height as f64,
            },
            to: NormPoint {
                x: to.0 as f64 / frame.bounds.width as f64,
                y: to.1 as f64 / frame.bounds.height as f64,
            },
            button: MouseButton::Left,
        };
        driver
            .apply(frame.observation_id, drag, CancellationToken::new())
            .await
            .unwrap();
        let events = driver.events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                ("button_at", MouseButton::Left, true, Some(from)),
                ("button_at", MouseButton::Left, false, Some(to)),
            ]
        );
    }
}
