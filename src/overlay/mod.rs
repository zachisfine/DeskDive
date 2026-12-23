use futures::{future::BoxFuture, stream::BoxStream};
use native::UiInput;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tiny_skia::Pixmap;
use tokio::time::Instant;

use crate::desktop::{NormPoint, Rect};

pub mod companion;
mod fake;
pub mod hud_snapshot;
mod layout;
#[cfg(target_os = "macos")]
mod macos;
mod native;
pub mod panel;
mod render;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub(crate) mod wayland;
#[cfg(target_os = "windows")]
mod win32;
#[cfg(target_os = "linux")]
mod x11;

pub use crate::control::{AnnotationLayer, AnnotationLifecycle, AnnotationOwner};
pub use crate::surface::tap::FrameTapState;
pub use fake::{FakeOverlay, NoopOverlay};
pub use layout::{DEFAULT_TOP_OFFSET, PillLayout};
#[cfg(target_os = "macos")]
pub use macos::run_with_appkit;
pub use native::NativeOverlay;
#[cfg(target_os = "linux")]
pub use native::NativeOverlay as X11Overlay;
pub use panel::PanelAction;
pub use render::RenderedScene;

/// The HUD for this machine. On Linux it follows the same session decision as
/// the desktop backend, so the two can never disagree about which display
/// server they are on.
pub fn platform_overlay() -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    platform_overlay_with_top_offset(DEFAULT_TOP_OFFSET)
}

pub fn platform_overlay_with_top_offset(
    top_offset: u32,
) -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    platform_overlay_with_options(HudOptions {
        top_offset,
        scale: None,
        ..Default::default()
    })
}

pub fn platform_overlay_with_options(
    options: HudOptions,
) -> Result<std::sync::Arc<dyn Overlay>, OverlayError> {
    if options.share_annotations && !cfg!(target_os = "windows") {
        return Err(OverlayError::Unavailable(
            crate::i18n::I18nCatalog::new(options.locale)
                .text(crate::i18n::MsgKey::ShareAnnotationsUnavailable)
                .into(),
        ));
    }
    #[cfg(target_os = "linux")]
    if uses_native_wayland(&crate::session::resolve()) {
        #[cfg(feature = "wayland")]
        match NativeOverlay::with_wayland_options(options) {
            Ok(overlay) => return Ok(std::sync::Arc::new(overlay)),
            Err(err) => {
                tracing::warn!(
                    "Native Wayland overlay unavailable ({err}). Continuing without one."
                );
                return Ok(std::sync::Arc::new(NoopOverlay::new()));
            }
        }
        #[cfg(not(feature = "wayland"))]
        {
            tracing::warn!(
                "No native Wayland overlay without --features wayland. Continuing without one."
            );
            return Ok(std::sync::Arc::new(NoopOverlay::new()));
        }
    }
    Ok(std::sync::Arc::new(NativeOverlay::with_options(options)?))
}

/// True when DeskDive will drive native Wayland. A Wayland desktop driven
/// through XWayland uses the X11 HUD like any X11 session.
#[cfg(target_os = "linux")]
fn uses_native_wayland(outcome: &crate::session::Outcome) -> bool {
    use crate::session::{Outcome, Session};
    matches!(outcome, Outcome::Ready { control, .. } if control.backend == Session::Wayland)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::session::{Control, How, Outcome, Session};

    #[test]
    fn normalized_rect_uses_signed_layer_bounds_and_only_native_hover() {
        let bounds = Rect {
            x: -1920,
            y: -10,
            width: 1920,
            height: 1080,
        };
        let shape = NormalizedRect {
            top_left: NormPoint { x: 0., y: 0. },
            bottom_right: NormPoint { x: 1., y: 1. },
        }
        .resolve(bounds)
        .unwrap();
        assert_eq!(shape, OverlayShape::Box { bounds });
        let layer = AnnotationLayer {
            owner: AnnotationOwner::Session,
            source_observation: None,
            source_bounds: bounds,
            topology_revision: Some(5),
            shapes: vec![shape],
            lifecycle: AnnotationLifecycle::ClearOnHover,
        };
        let cursor = Some((-1, 0));
        assert_eq!(layer.hover_point(None, 5), None);
        assert_eq!(layer.hover_point(cursor, 6), None);
        assert_eq!(layer.hover_point(cursor, 5), cursor);
        assert_eq!(layer.hover_point(Some((0, 0)), 5), None);
        assert!(!HudContext::default().sharing());
    }

    fn ready(session: Session, backend: Session) -> Outcome {
        Outcome::Ready {
            session,
            how: How::Remembered,
            control: Control {
                backend,
                note: None,
            },
        }
    }

    #[test]
    fn only_native_wayland_routes_to_wayland_overlay() {
        assert!(uses_native_wayland(&ready(
            Session::Wayland,
            Session::Wayland
        )));
        assert!(!uses_native_wayland(&ready(Session::X11, Session::X11)));
        // Wayland detected, driven through XWayland: the X11 HUD applies.
        assert!(!uses_native_wayland(&ready(Session::Wayland, Session::X11)));
        // Nothing to drive means no decision here; the X11 overlay reports why.
        assert!(!uses_native_wayland(&Outcome::Headless));
        assert!(!uses_native_wayland(&Outcome::Unsupported {
            session: Session::Wayland,
            how: How::Remembered,
            reason: String::new(),
        }));
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HudOptions {
    pub share_annotations: bool,
    /// Physical pixels, including on Retina displays.
    pub top_offset: u32,
    pub scale: Option<f32>,
    pub anchor: crate::config::HudAnchor,
    pub style: crate::config::HudStyle,
    pub skin: crate::config::SkinId,
    pub locale: crate::i18n::Locale,
    /// Effective HUD display, independent of the capture monitor.
    pub monitor_id: Option<String>,
}

impl Default for HudOptions {
    fn default() -> Self {
        Self {
            share_annotations: false,
            top_offset: DEFAULT_TOP_OFFSET,
            scale: None,
            anchor: crate::config::HudAnchor::default(),
            style: crate::config::HudStyle::default(),
            skin: crate::config::SkinId::default(),
            locale: crate::i18n::Locale::default(),
            monitor_id: None,
        }
    }
}

impl HudOptions {
    /// Override only HUD placement. Keep the existing display fallback when
    /// neither the CLI nor the UI configuration selects a HUD monitor.
    pub fn with_hud_monitor(mut self, monitor: Option<String>) -> Self {
        self.monitor_id = monitor.or(self.monitor_id);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureStrategy {
    Native,
    Hide,
    Reconstruct,
}

#[derive(Clone, Debug, Default)]
pub struct HudContext {
    pub frame_tap: FrameTapState,
    /// Retain ownership and lifecycle when presenting a Guide scene.
    pub annotations: Option<std::sync::Arc<AnnotationLayer>>,
    /// Presentation-only companion ring. Physical F8 uses pointing_cue.
    pub pointer_hint: Option<crate::host::PointerHint>,
    /// Local conversational pointer, excluded from shared annotations.
    pub pointing_cue: Option<NormPoint>,
    pub pause_cause: Option<crate::control::PauseCause>,
    pub error_pause: bool,
    pub notice: Option<crate::i18n::MsgKey>,
    pub generation_id: u64,
    pub command: Option<std::sync::Arc<str>>,
    pub presentation: HudPresentation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudTarget {
    pub point: (i32, i32),
    pub bounds: Option<Rect>,
}

/// Only one surface owns the trusted slot. Dry-run steps carry no activation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HudPresentation {
    #[default]
    None,
    Trusted(TrustedPresentation),
    DryRun(Vec<ConfirmPreview>),
}

impl HudContext {
    pub fn sharing(&self) -> bool {
        self.frame_tap == FrameTapState::Sharing
    }

    /// The Owner expires hints. Never remap a companion ring to another display.
    pub fn pointing_ring(&self, display: &str, bounds: Rect, topology: u64) -> Option<NormPoint> {
        if !matches!(self.presentation, HudPresentation::None) {
            return None;
        }
        self.pointing_cue.or_else(|| {
            self.pointer_hint
                .as_ref()
                .filter(|hint| {
                    hint.display_id == display
                        && hint.bounds == bounds
                        && hint.topology_revision == topology
                        && hint.ttl_ms > 0
                })
                .map(|hint| hint.point)
        })
    }

    pub fn review_target(&self) -> Option<HudTarget> {
        let HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            preview: Some(preview),
            ..
        }) = &self.presentation
        else {
            return None;
        };
        Some(match preview.geometry {
            PreviewGeometry::Target(target) => target,
            PreviewGeometry::Drag { to, .. } => HudTarget {
                point: to,
                bounds: None,
            },
        })
    }
}

/// A ring at the pinned physical pixel with an optional box, or a drag vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewGeometry {
    Target(HudTarget),
    Drag { from: (i32, i32), to: (i32, i32) },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmPreview {
    pub geometry: PreviewGeometry,
    pub label: Option<String>,
    pub step_index: Option<std::num::NonZeroUsize>,
}

impl ConfirmPreview {
    pub fn target(target: HudTarget) -> Self {
        Self {
            geometry: PreviewGeometry::Target(target),
            label: None,
            step_index: None,
        }
    }

    pub fn drag(from: (i32, i32), to: (i32, i32)) -> Self {
        Self {
            geometry: PreviewGeometry::Drag { from, to },
            label: None,
            step_index: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudPhase {
    Thinking,
    Locating,
    Moving,
    Clicking,
    Dragging,
    Scrolling,
    Typing,
    Checking,
}

#[derive(Clone, Debug)]
pub struct HudCue {
    pub generation_id: u64,
    pub seq: u64,
    pub at: Instant,
    pub kind: HudCueKind,
}

#[derive(Clone, Debug)]
pub enum HudCueKind {
    Partial(String),
    Phase(HudPhase),
    Pointer { at: (i32, i32) },
    Target(HudTarget),
    Drag { from: (i32, i32), to: (i32, i32) },
    Click { at: (i32, i32) },
    Shortcut(String),
    ActionFinished,
}

// The renderer owns trust and labels. OS surfaces only receive committed pixels.
type ResultOf<T> = Result<T, OverlayError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InputShape {
    rect: Rect,
    radius_px: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaceKind {
    Pill,
    Companion,
    Trusted,
}

struct DrawUpdate<'a> {
    pub canvas: Option<&'a Pixmap>,
    #[cfg(windows)]
    pub recording_canvas: Option<&'a Pixmap>,
    pub pill: &'a Pixmap,
    pub panel: Option<(&'a Pixmap, Rect)>,
    pub panel_dirty: bool,
    pub workspace: Rect,
    pub pill_bounds: Rect,
    /// Local Canvas pixels. None denotes a complete upload.
    pub damage: Option<&'a [Rect]>,
    pub pill_dirty: bool,
    pub pill_damage: Option<Rect>,
    pub dock_id: &'a str,
    pub face: FaceKind,
    pub pill_input: Option<InputShape>,
    pub panel_input: Option<InputShape>,
}

trait Surfaces {
    #[allow(dead_code)]
    fn poll_interval(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_millis(16))
    }
    fn waker(&self) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
        None
    }
    fn wait(&mut self, _timeout: Option<std::time::Duration>) -> ResultOf<()> {
        Ok(())
    }
    fn set_wake(&mut self, _wake: std::sync::Arc<dyn Fn() + Send + Sync>) {}
    fn take_canvas_reset(&mut self) -> bool {
        false
    }
    fn clean_recording(&self) -> bool {
        false
    }
    fn supports_confirmation(&self) -> bool {
        true
    }
    #[cfg(target_os = "linux")]
    fn set_visibility_hook(&mut self, _hook: crate::desktop::x11::HideHook) -> ResultOf<()> {
        Ok(())
    }
    fn review_scroll_hit(&mut self, _hit: Option<(u64, Rect)>) {}
    fn permission_scroll_hit(&mut self, _hit: (u64, Rect)) {
        self.review_scroll_hit(None);
    }
    fn editor_draft(&mut self, _draft: &str, _marked: Option<&native::ImeEdit>) {}
    /// Server-clock barrier for input generated before a changed layout.
    fn presentation_time(&mut self) -> ResultOf<Option<u32>> {
        Ok(None)
    }
    /// Finish any asynchronous Pill upload before acknowledging Frame Tap.
    fn confirm_pill_visible(&mut self) -> ResultOf<()> {
        Err(OverlayError::sharing_unavailable())
    }
    fn capture_strategy(&self) -> ResultOf<CaptureStrategy> {
        Ok(if self.capture_excluded()? {
            CaptureStrategy::Native
        } else {
            CaptureStrategy::Hide
        })
    }
    fn pointer_position(&self) -> ResultOf<Option<(i32, i32)>> {
        Ok(None)
    }
    /// Full-frame backends still display discrete cues but cannot cheaply
    /// track a moving pointer or animate a fade on the Canvas.
    fn supports_partial_canvas_updates(&self) -> bool {
        false
    }
    fn supports_transient_canvas(&self) -> bool {
        false
    }
    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>>;
    fn ui_scale(&self, display: &crate::desktop::MonitorInfo) -> ResultOf<f32> {
        Ok(display.scale_factor as f32)
    }
    fn draw_with_annotations(
        &mut self,
        update: DrawUpdate<'_>,
        annotations: Option<&Pixmap>,
    ) -> ResultOf<()> {
        if annotations.is_some() {
            return Err(OverlayError::Unavailable(
                "Annotation sharing is unavailable".into(),
            ));
        }
        self.draw_update(update)
    }
    fn draw_update(&mut self, update: DrawUpdate<'_>) -> ResultOf<()> {
        let _ = (
            update.damage,
            update.pill_dirty,
            update.pill_damage,
            update.panel,
            update.panel_dirty,
            update.dock_id,
            update.face,
            update.pill_input,
            update.panel_input,
        );
        self.draw(
            update.canvas,
            update.pill,
            update.workspace,
            update.pill_bounds,
        )
    }

    fn capture_excluded(&self) -> ResultOf<bool> {
        Ok(false)
    }
    fn workspace(&self) -> ResultOf<Rect>;
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> ResultOf<()>;
    fn set_visible(&mut self, visible: bool) -> ResultOf<()>;
    fn set_editing(&mut self, editing: bool) -> ResultOf<()>;
    fn poll(&mut self) -> ResultOf<Vec<UiInput>>;
}

/// Independent of a review ID. Previews also need an identity, and retrying
/// the same review must never revive its cancelled worker request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PresentationTicket {
    id: u64,
    dry_run: bool,
}

#[derive(Default)]
enum SlotState {
    #[default]
    Empty,
    Pending(PresentationTicket),
    Active(PresentationTicket),
}

#[derive(Clone, Default)]
pub struct PresentationSlot(std::sync::Arc<std::sync::Mutex<SlotState>>);

struct Reservation<'a> {
    slot: &'a PresentationSlot,
    ticket: PresentationTicket,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut state = self.slot.0.lock().unwrap();
        // A preview belongs to its future until acknowledgement or cancellation.
        // A committed trusted card belongs to the display until explicit dismissal.
        if matches!(*state, SlotState::Pending(ticket) if ticket == self.ticket)
            || matches!(*state, SlotState::Active(ticket) if ticket == self.ticket && ticket.dry_run)
        {
            *state = SlotState::Empty;
        }
    }
}

impl PresentationSlot {
    fn reserve(&self, presentation: &HudPresentation) -> Option<Reservation<'_>> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut state = self.0.lock().unwrap();
        if !matches!(*state, SlotState::Empty) {
            return None;
        }
        let ticket = PresentationTicket {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            dry_run: matches!(presentation, HudPresentation::DryRun(_)),
        };
        *state = SlotState::Pending(ticket);
        Some(Reservation { slot: self, ticket })
    }

    /// The worker takes ownership before mutating the HUD. Cancellation and
    /// this handoff serialize under one short lock, never held during OS calls.
    fn commit(
        &self,
        ticket: PresentationTicket,
        draw: impl FnOnce() -> ResultOf<()>,
    ) -> ResultOf<()> {
        {
            let mut state = self.0.lock().unwrap();
            if !matches!(*state, SlotState::Pending(id) if id == ticket) {
                return Err(OverlayError::Unavailable("Presentation cancelled".into()));
            }
            *state = SlotState::Active(ticket);
        }
        draw().inspect_err(|_| self.dismiss(Some(ticket)))
    }

    fn dismiss(&self, ticket: Option<PresentationTicket>) {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, SlotState::Active(id) if ticket.is_none_or(|t| t == id)) {
            *state = SlotState::Empty;
        }
    }
}

fn present_exclusive<O: Overlay + ?Sized>(
    overlay: &O,
    scene: Scene,
    context: HudContext,
) -> BoxFuture<'_, ResultOf<()>> {
    let Some(claim) = overlay
        .presentation_slot()
        .reserve(&context.presentation)
        .filter(|_| overlay.active_trusted().is_none())
    else {
        return Box::pin(async {
            Err(OverlayError::Unavailable(
                "Presentation slot is busy".into(),
            ))
        });
    };
    Box::pin(claim.present(overlay, scene, context))
}

impl Reservation<'_> {
    // Move the whole guard into the future. Capturing just the copyable
    // ticket and slot reference would release the reservation before polling.
    async fn present<O: Overlay + ?Sized>(
        self,
        overlay: &O,
        scene: Scene,
        context: HudContext,
    ) -> ResultOf<()> {
        overlay.present_reserved(scene, context, self.ticket).await
    }
}

pub trait Overlay: Send + Sync {
    fn presentation_slot(&self) -> &PresentationSlot;

    fn active_trusted(&self) -> Option<TrustedPresentation> {
        None
    }

    /// Queued surfaces carry the ticket to the thread that performs the draw.
    fn present_reserved(
        &self,
        scene: Scene,
        context: HudContext,
        _ticket: PresentationTicket,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.present_hud(scene, context)
    }

    fn present_trusted(
        &self,
        mut scene: Scene,
        mut context: HudContext,
        card: TrustedPresentation,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        match &card {
            TrustedPresentation::DesktopReview { prompt, .. } => {
                scene.pill = PillState::Reviewing(prompt.clone())
            }
            TrustedPresentation::AgentPermission { .. } => scene.pill = PillState::Running,
        }
        scene.shapes.clear();
        context.annotations = None;
        context.presentation = HudPresentation::Trusted(card);
        present_exclusive(self, scene, context)
    }

    fn present_dry_run(
        &self,
        scene: Scene,
        mut context: HudContext,
        mut steps: Vec<ConfirmPreview>,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        if matches!(scene.pill, PillState::Reviewing(_)) {
            return Box::pin(async {
                Err(OverlayError::Unavailable(
                    "Trusted presentation already active".into(),
                ))
            });
        }
        for (index, step) in steps.iter_mut().enumerate() {
            if step.step_index.is_none() {
                step.step_index = std::num::NonZeroUsize::new(index + 1);
            }
        }
        context.presentation = HudPresentation::DryRun(steps);
        present_exclusive(self, scene, context)
    }

    /// Only interactive adapters that can attest the origin of a click opt in.
    fn supports_confirmation(&self) -> bool {
        false
    }
    fn is_visible_surface(&self) -> bool {
        self.supports_confirmation()
    }
    /// Revoke outstanding transport writes as soon as the indicator disappears.
    fn bind_frame_tap(&self, _connection: crate::surface::LocalConnection) {}
    /// Acknowledge Sharing only once a persistent indicator is visible.
    /// Failure or loss of visibility must prevent further tap delivery.
    fn set_frame_tap(&self, state: FrameTapState) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            if state == FrameTapState::Sharing {
                return Err(OverlayError::Unavailable(
                    "Sharing indicator unavailable".into(),
                ));
            }
            Ok(())
        })
    }
    fn toggle_quick_panel(&self) {}

    fn present_hud(
        &self,
        scene: Scene,
        context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        if matches!(
            context.presentation,
            HudPresentation::Trusted(TrustedPresentation::AgentPermission { .. })
        ) {
            return Box::pin(async {
                Err(OverlayError::Unavailable(
                    "Agent permission UI unavailable".into(),
                ))
            });
        }
        self.present(scene)
    }
    /// Normal completion can leave a just-acknowledged click or shortcut
    /// visible until its deadline. Interruptions always use present_hud.
    fn finish_hud(
        &self,
        scene: Scene,
        context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.present_hud(scene, context)
    }
    /// Stop accepting cues from a cancelled turn before input cleanup awaits.
    fn invalidate_feedback(&self, _generation_id: u64) {}
    fn feedback(&self, _cue: HudCue) {}
    fn set_motion_trail(&self, _enabled: bool) {}
    fn start_visual_replay(
        &self,
        _steps: crate::telemetry::history::HistorySteps,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async {
            Err(OverlayError::Unavailable(
                "Visual replay unavailable".into(),
            ))
        })
    }
    fn cancel_visual_replay(&self) {}
    fn set_locale(&self, _locale: crate::i18n::Locale) {}
    fn set_skin(&self, _skin: crate::config::SkinId) {}
    fn set_hud_anchor(&self, _anchor: crate::config::HudAnchor) {}
    fn set_hud_style(&self, _style: crate::config::HudStyle) {}
    fn set_tray_availability(&self, _availability: crate::tray::TrayAvailability) {}
    fn set_quick_panel(&self, _panel: panel::QuickPanel) {}
    fn set_companion_outcome(&self, _outcome: crate::control::CommandOutcome) {}
    fn panel_actions(&self) -> BoxStream<'static, panel::PanelAction> {
        Box::pin(futures::stream::pending())
    }
    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        None
    }

    fn clear_trusted(&self, _presentation_id: u64) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>>;
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>>;
    /// Paired with restore_after_capture even if the capture itself fails.
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>>;
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub revision: u64,
    /// Reference rectangle for normalized points on the annotation canvas.
    pub bounds: Rect,
    pub shapes: Vec<OverlayShape>,
    pub pill: PillState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayShape {
    Circle { center: NormPoint, radius_px: f64 },
    Box { bounds: Rect },
    Arrow { from: NormPoint, to: NormPoint },
    Label { at: NormPoint, text: String },
}

/// Inclusive normalized pixel centers. Resolve once against the original
/// annotation bounds so the existing desktop-pixel Box survives rebasing.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizedRect {
    pub top_left: NormPoint,
    pub bottom_right: NormPoint,
}

impl NormalizedRect {
    pub fn resolve(self, source: Rect) -> Result<OverlayShape, crate::desktop::DesktopError> {
        let (x, y) = self.top_left.to_pixel(source)?;
        let (right, bottom) = self.bottom_right.to_pixel(source)?;
        if self.top_left.x >= self.bottom_right.x || self.top_left.y >= self.bottom_right.y {
            return Err(crate::desktop::DesktopError::InvalidInput(
                "annotation rectangle".into(),
            ));
        }
        Ok(OverlayShape::Box {
            bounds: Rect {
                x,
                y,
                width: right.abs_diff(x) + 1,
                height: bottom.abs_diff(y) + 1,
            },
        })
    }
}

impl AnnotationLayer {
    /// Only a verified native cursor can trigger a shape hit test. A cue or
    /// last commanded position is never an acceptable substitute.
    pub fn hover_point(
        &self,
        native_cursor: Option<(i32, i32)>,
        topology: u64,
    ) -> Option<(i32, i32)> {
        native_cursor.filter(|&(x, y)| {
            self.lifecycle == AnnotationLifecycle::ClearOnHover
                && self.topology_revision == Some(topology)
                && self.source_bounds.contains(x, y)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PillState {
    Ready,
    Listening,
    Running,
    Paused,
    Editing,
    Reviewing(ReviewPrompt),
    Terminated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewAction {
    StillExport,
    Move,
    Click {
        button: crate::desktop::MouseButton,
        count: u8,
    },
    Drag,
    Scroll {
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Text {
        characters: usize,
    },
    Paste {
        characters: Option<usize>,
    },
    Wait {
        ms: u64,
    },
    LaunchApp,
    OpenUrl,
    FocusWindow,
    Block {
        steps: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewDetails {
    pub action: ReviewAction,
    pub target: Option<String>,
    pub application: Option<String>,
    pub display: Option<u32>,
    pub effect: Option<String>,
}

impl ReviewDetails {
    pub fn from_summary(summary: impl Into<String>) -> std::sync::Arc<Self> {
        let summary = summary.into();
        std::sync::Arc::new(Self {
            action: ReviewAction::Click {
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
            target: (!summary.trim().is_empty()).then_some(summary),
            application: None,
            display: None,
            effect: None,
        })
    }

    pub fn fallback_summary(&self) -> String {
        if let Some(effect) = self.effect.as_deref().filter(|s| !s.trim().is_empty()) {
            return effect.to_owned();
        }
        if let Some(target) = self.target.as_deref().filter(|s| !s.trim().is_empty()) {
            return target.to_owned();
        }
        match &self.action {
            ReviewAction::StillExport => "Save screenshot".into(),
            ReviewAction::Move => "Move pointer".into(),
            ReviewAction::Click { count: 2, .. } => "Double click".into(),
            ReviewAction::Click {
                button: crate::desktop::MouseButton::Right,
                ..
            } => "Right click".into(),
            ReviewAction::Click { .. } => "Click".into(),
            ReviewAction::Drag => "Drag".into(),
            ReviewAction::Scroll { delta } => format!("Scroll ({delta})"),
            ReviewAction::Key { chord } => format!("Press {}", chord.join("+")),
            ReviewAction::Text { characters } => format!("Type text ({characters} chars)"),
            ReviewAction::Paste { characters } => match characters {
                Some(n) => format!("Paste text ({n} chars)"),
                None => "Paste".into(),
            },
            ReviewAction::Wait { ms } => format!("Wait ({ms} ms)"),
            ReviewAction::LaunchApp => "Launch application".into(),
            ReviewAction::OpenUrl => "Open URL".into(),
            ReviewAction::FocusWindow => "Focus window".into(),
            ReviewAction::Block { steps } => format!("Action block ({steps} steps)"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewPrompt {
    pub review_id: u64,
    pub presentation_id: u64,
    pub details: std::sync::Arc<ReviewDetails>,
    pub deadline: Instant,
}

/// The single trusted slot. Neither kind of card is a Quick Panel action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustedPresentation {
    DesktopReview {
        prompt: ReviewPrompt,
        preview: Option<ConfirmPreview>,
    },
    AgentPermission {
        presentation_id: u64,
        uplink_name: String,
        request: crate::daemon::AgentPermissionRequest,
    },
}

impl TrustedPresentation {
    /// A repeated option ID on a later card never authorizes the new request.
    pub fn agent_decision<'a>(
        &self,
        event: &'a OverlayEvent,
    ) -> Option<&'a crate::daemon::AgentPermissionDecision> {
        match (self, event) {
            (
                Self::AgentPermission {
                    presentation_id,
                    request,
                    ..
                },
                OverlayEvent::AgentPermissionDecided {
                    presentation_id: selected,
                    decision,
                },
            ) if presentation_id == selected && request.offers(decision) => Some(decision),
            _ => None,
        }
    }

    pub fn presentation_id(&self) -> u64 {
        match self {
            Self::DesktopReview { prompt, .. } => prompt.presentation_id,
            Self::AgentPermission {
                presentation_id, ..
            } => *presentation_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewActivation {
    pub review_id: u64,
    pub presentation_id: u64,
    pub verified_origin: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayEvent {
    StopClicked,
    ConfirmClicked(ReviewActivation),
    AgentPermissionDecided {
        presentation_id: u64,
        decision: crate::daemon::AgentPermissionDecision,
    },
    CancelClicked(u64),
    BeginEdit,
    CancelEdit,
    SubmitCommand(String),
    ResumeClicked,
}

#[derive(Debug, Error)]
pub enum OverlayError {
    #[error("Overlay unavailable: {0}")]
    Unavailable(String),
    #[error("Overlay operation failed: {0}")]
    Backend(String),
}
