//! Desktop coordinates refer to the source display, even for downscaled captures.

use std::sync::Arc;

use futures::{future::BoxFuture, stream::BoxStream};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

mod driver;
pub mod fake;
pub mod focus;
mod geometry;
pub mod index;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod kwin;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
pub mod preflight;
pub mod semantic;
pub mod viewport;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod wayland;
#[cfg(target_os = "windows")]
pub(crate) mod win32;
#[path = "win32/plan.rs"]
pub mod win32_plan;
#[cfg(target_os = "linux")]
pub mod x11;
#[cfg(target_os = "linux")]
pub(crate) mod xdg;

pub use driver::FRAME_HISTORY_BYTES;
use driver::{DesktopCore, Driver};
pub use fake::FakeDesktop;
pub use focus::{FocusCandidate, FocusMatch};
pub use geometry::{CoordinateMapper, LogicalPoint};
pub use index::{ObservationIndex, ObservationRef, ObservationStamp};
#[cfg(target_os = "macos")]
pub use macos::MacDesktop;
pub use preflight::{CheckResult, SurfaceEvidence, TargetBinding, WindowGeometry, WindowIdentity};
pub use semantic::{EntryEvidence, EntryReason, EntrySource, EntryState, SemanticSnapshot};
pub use viewport::{CoordinateSpace, ObservationViewport, ViewId, ViewRegion};
#[cfg(target_os = "windows")]
pub use win32::Win32Desktop;
/// Per-driver ledger of exact press-time strokes, including modifier changes.
/// Release and rollback run in reverse order and retain every failed up edge.
pub use win32_plan::Keys as PressedKeys;
#[cfg(target_os = "linux")]
pub use x11::X11Desktop;

/// The backend for an explicit session. Callers that already know the answer,
/// such as the CLI after asking the user, use this instead of detection.
#[cfg(target_os = "linux")]
pub fn desktop_for(
    session: crate::session::Session,
) -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    use crate::session::Session;
    match session {
        Session::X11 => Ok(Arc::new(X11Desktop::new()?)),
        #[cfg(feature = "wayland")]
        Session::Wayland => wayland::connect(),
        #[cfg(not(feature = "wayland"))]
        Session::Wayland => Err(DesktopError::Unavailable(
            crate::session::NO_WAYLAND_BUILD.into(),
        )),
    }
}

/// A missing display is a real initialization error. Headless clients can opt
/// into FakeDesktop explicitly without mistaking simulated actions for real ones.
///
/// On Linux this follows [`crate::session::resolve`], the same decision `doctor`
/// and the overlay use.
pub fn platform_desktop() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    platform_desktop_with_settings(&Default::default())
}

pub fn platform_desktop_with_settings(
    _settings: &crate::config::ControlSettings,
) -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    #[cfg(target_os = "linux")]
    {
        use crate::session::{Outcome, resolve};
        match resolve() {
            Outcome::Ready { control, .. } => {
                match control.note {
                    Some(note) => tracing::info!("{note}"),
                    None if control.backend == crate::session::Session::Wayland => {
                        tracing::warn!(
                            "Wayland support is in development: screen capture works, \
                             but mouse and keyboard control are not available yet."
                        );
                    }
                    None => {}
                }
                #[cfg(feature = "wayland")]
                if control.backend == crate::session::Session::Wayland {
                    return Ok(Arc::new(wayland::WaylandDesktop::with_settings(_settings)?));
                }
                desktop_for(control.backend)
            }
            Outcome::Unsupported { reason, .. } => Err(DesktopError::Unavailable(reason)),
            Outcome::NeedsChoice { reason, .. } => Err(DesktopError::Unavailable(format!(
                "{reason}. Choose one with --session wayland or --session x11"
            ))),
            Outcome::Unreachable { reason } => Err(DesktopError::Unavailable(reason)),
            Outcome::Headless => Err(DesktopError::Unavailable(
                "no display found. Run inside a graphical session".into(),
            )),
        }
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Arc::new(Win32Desktop::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(MacDesktop::new()?))
    }
}

fn ctrl_v() -> Vec<String> {
    vec!["Ctrl".into(), "v".into()]
}

/// Quartz needs an explicit click count on the event for a multi-click.
pub(crate) const SUPPORTS_SAMPLED_MULTI_CLICK: bool = !cfg!(target_os = "macos");

/// Primary modifier and the browser history shortcuts for this desktop.
pub(crate) const BROWSER_SHORTCUTS: (&str, [&str; 2], [&str; 2]) = if cfg!(target_os = "macos") {
    ("Cmd", ["Cmd", "["], ["Cmd", "]"])
} else {
    ("Ctrl", ["Alt", "Left"], ["Alt", "Right"])
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextEntryEvidence {
    Clear,
    UnknownFocus {
        application: String,
        window_id: String,
    },
    Protected,
    Unavailable,
}

/// Proof for the entire native capture source, before cropping. Missing window
/// identity or incomplete enumeration cannot establish coverage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppCoverage {
    Covered,
    Excluded,
    #[default]
    Uncertain,
}

impl From<AppCoverage> for CheckResult {
    fn from(proof: AppCoverage) -> Self {
        match proof {
            AppCoverage::Covered => Self::Matched,
            AppCoverage::Excluded => Self::Changed,
            AppCoverage::Uncertain => Self::Unavailable,
        }
    }
}

pub trait DesktopBackend: Send + Sync {
    fn source_revision(&self, _observation_id: u64) -> u64 {
        0
    }

    fn binding(&self) -> crate::surface::SurfaceBinding {
        crate::surface::SurfaceBinding {
            reference: crate::surface::SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 1,
            },
            kind: crate::surface::SurfaceKind::Native,
        }
    }

    fn adapter_events(&self) -> BoxStream<'static, crate::surface::AdapterMessage> {
        Box::pin(futures::stream::pending())
    }
    fn external_intervention(&self) -> bool {
        false
    }
    fn layout_revision(&self, _id: u64) -> Option<u64> {
        None
    }

    fn external(
        &self,
    ) -> Option<(
        &crate::surface::external::ExternalSurface,
        &dyn crate::surface::external::ExternalActuator,
    )> {
        None
    }

    fn supports_hold(&self) -> bool {
        false
    }

    /// Press only. Owner independently schedules release and reconciles late completion.
    fn press_group(
        &self,
        _inputs: crate::control::HeldGroup,
        _target: TargetBinding,
        _token: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async { Err(DesktopError::Unavailable("Hold unavailable".into())) })
    }

    fn held_inputs(&self) -> Option<crate::control::HeldInputs> {
        None
    }

    /// Bind the disclosure policy before the first capture, including passive reads.
    fn configure_exclusions(&self, apps: &[String]) -> Result<(), DesktopError> {
        if apps.is_empty() {
            Ok(())
        } else {
            Err(DesktopError::Unavailable(
                "App exclusion coverage unavailable".into(),
            ))
        }
    }

    /// Check the full native source before any ROI, scaling or publication.
    fn app_coverage(&self, _source: Rect, excluded_apps: &[String]) -> AppCoverage {
        if excluded_apps.is_empty() {
            AppCoverage::Covered
        } else {
            AppCoverage::Uncertain
        }
    }

    fn check_app_exclusion(&self, source: Rect, excluded_apps: &[String]) -> CheckResult {
        self.app_coverage(source, excluded_apps).into()
    }

    fn window_identity(&self, frame: &Observation) -> Option<WindowIdentity> {
        frame.active_window.as_ref().map(WindowIdentity::from)
    }

    fn hit_window(
        &self,
        _anchor: (i32, i32),
        _foreground: &WindowIdentity,
    ) -> Option<WindowIdentity> {
        None
    }

    /// Metadata from this observation only. Never use it to map capture pixels.
    fn window_geometry(&self, _observation_id: u64) -> Option<WindowGeometry> {
        None
    }

    fn preflight<'a>(&'a self, _target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        Box::pin(std::future::ready(CheckResult::Unavailable))
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>>;

    /// Capture a HUD-excluded frame without mutating the 16-slot observation pool
    /// or incrementing the foreground observation sequence.
    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.observe(request)
    }

    /// Resolve points against the named observation. Reject stale geometry and
    /// release held inputs on cancellation or failure.
    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>>;

    /// Capture-only wrappers may delegate to apply. A Wayland Stage 3 backend
    /// must override this method to preserve Calm dwell and cursor checks.
    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: crate::control::ActionPacing,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let _ = pacing;
        self.apply(observation_id, primitive, cancellation_token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>>;
    /// Presentation hit by this wheel sample, as attested at receipt.
    fn review_scroll_owner(&self, _event: &InputEvent) -> Option<u64> {
        None
    }
    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        Box::pin(async { Ok(TextEntryEvidence::Unavailable) })
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>>;
    fn capabilities(&self) -> Capabilities;
    /// Native shortcut for pasting the current clipboard contents.
    fn paste_chord(&self) -> Vec<String> {
        ctrl_v()
    }
    /// Name of the capture helper, when one is used, for diagnostics.
    fn capture_backend(&self) -> Option<&'static str> {
        None
    }
    /// Visible top-level windows available for `focus_window` ranking.
    /// Returns `Ok(None)` when the backend does not support window enumeration.
    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        Box::pin(async { Ok(None) })
    }
    /// Activate a window previously returned by `list_windows` by exact ID.
    /// Returns `Ok(false)` when direct window-ID activation is unavailable.
    fn focus_window_by_id(&self, _id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        Box::pin(async { Ok(false) })
    }
    /// The caller validates HTTP(S). Keep the full URL intact and recheck
    /// cancellation on the STA worker immediately before ShellExecuteExW.
    /// Cancellation across the OS call must return Uncertain.
    fn open_url<'a>(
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
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRequest {
    /// None selects the virtual desktop.
    pub monitor_id: Option<String>,
    /// Maximum output (width, height) in pixels, preserving aspect ratio.
    pub max_size: Option<(u32, u32)>,
}

#[derive(Clone)]
pub struct Observation {
    pub observation_id: u64,
    pub captured_at: Instant,
    pub bounds: Rect,
    pub frame: Arc<RgbaImage>,
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
    /// None when the pointer is outside the captured region.
    pub pointer: Option<PointerState>,
}

impl std::fmt::Debug for Observation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observation")
            .field("monitors", &self.monitors.len())
            .finish_non_exhaustive()
    }
}

/// Capture identity and source geometry survive eviction of the raster.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservationMeta {
    pub observation_id: u64,
    pub captured_at: Instant,
    pub bounds: Rect,
    pub frame_size: (u32, u32),
    /// None denotes a virtual desktop capture, even on a single display.
    pub monitor_id: Option<String>,
    pub monitors: Vec<MonitorInfo>,
}

impl MonitorInfo {
    /// Signed offset from the desktop coordinate origin in physical pixels.
    pub fn virtual_origin(&self) -> (i32, i32) {
        (self.bounds.x, self.bounds.y)
    }

    /// Logical bounds local to this display. Keep the physical origin separate
    /// so fractional DPI never scales another display's offset.
    pub fn logical_bounds(&self) -> Rect {
        let logical = |pixels| (f64::from(pixels) / self.scale_factor).round().max(1.) as u32;
        Rect {
            x: 0,
            y: 0,
            width: logical(self.bounds.width),
            height: logical(self.bounds.height),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: String,
    pub bounds: Rect,
    /// Physical pixels per logical unit.
    pub scale_factor: f64,
    pub primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_area: Option<Rect>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: String,
    pub title: String,
    pub app: Option<String>,
    /// Whether the focused control is known to accept text edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    pub bounds: Option<Rect>,
}

impl std::fmt::Debug for WindowInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowInfo")
            .field("editable", &self.editable)
            .finish_non_exhaustive()
    }
}

/// Virtual desktop pixels. Monitors may extend left of or above the origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Each axis spans [0, 1] from the first to the last pixel of the observation.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormPoint {
    pub x: f64,
    pub y: f64,
}

/// A sampled pointer position, held buttons and wheel delta since the last sample.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PointerState {
    pub point: NormPoint,
    pub left: bool,
    pub right: bool,
    pub scroll: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Primitive {
    Move {
        point: NormPoint,
    },
    Click {
        point: NormPoint,
        button: MouseButton,
        count: u8,
    },
    Press {
        button: MouseButton,
    },
    Release {
        button: MouseButton,
    },
    Drag {
        from: NormPoint,
        to: NormPoint,
        button: MouseButton,
    },
    Scroll {
        target: NormPoint,
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSource {
    Physical,
    Synthetic,
    ExternalInjected,
}

impl InputSource {
    pub fn may_interrupt(self, interrupt_on_external_input: bool) -> bool {
        match self {
            Self::Physical => true,
            Self::Synthetic => false,
            Self::ExternalInjected => interrupt_on_external_input,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum F8Edge {
    Down,
    Up,
}

/// One latch per native event stream. Feed only samples identified as F8 by
/// that backend, including its native repeat flag. Injection cannot end a hold.
#[derive(Default)]
pub struct PhysicalF8 {
    down: bool,
}

impl PhysicalF8 {
    pub fn edge(&mut self, source: InputSource, pressed: bool, repeat: bool) -> Option<InputKind> {
        if source != InputSource::Physical || repeat || self.down == pressed {
            return None;
        }
        self.down = pressed;
        Some(InputKind::Key {
            key: "F8".into(),
            pressed,
        })
    }
}

#[derive(Clone, PartialEq)]
pub struct InputEvent {
    pub source: InputSource,
    /// Local receipt time, used for takeover and never projected from a device clock.
    pub at: Instant,
    /// Wrapping server clock for intervals between input events only.
    pub server_time_ms: Option<u32>,
    pub kind: InputKind,
}

impl std::fmt::Debug for InputEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputEvent")
            .field("source", &self.source)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl InputEvent {
    pub(crate) fn is_interrupting_escape(&self, interrupt_on_external_input: bool) -> bool {
        self.source.may_interrupt(interrupt_on_external_input)
            && matches!(&self.kind, InputKind::Key { key, pressed: true }
                if key.eq_ignore_ascii_case("escape") || key.eq_ignore_ascii_case("esc"))
    }

    pub fn f8_edge(&self, conversational_pointing: bool) -> Option<F8Edge> {
        match &self.kind {
            InputKind::Key { key, pressed }
                if conversational_pointing
                    && self.source == InputSource::Physical
                    && key.eq_ignore_ascii_case("F8") =>
            {
                Some(if *pressed { F8Edge::Down } else { F8Edge::Up })
            }
            _ => None,
        }
    }

    pub(crate) fn interval_since(&self, earlier: &Self) -> Option<std::time::Duration> {
        match (self.server_time_ms, earlier.server_time_ms) {
            (Some(now), Some(then)) => Some(std::time::Duration::from_millis(
                now.wrapping_sub(then).into(),
            )),
            _ => self.at.checked_duration_since(earlier.at),
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum InputKind {
    /// Relative displacement in physical pixels.
    Motion {
        dx: f64,
        dy: f64,
    },
    Button {
        button: MouseButton,
        pressed: bool,
        /// The interactive overlay handles its own clicks during review.
        on_overlay: bool,
    },
    Scroll {
        delta: i32,
    },
    Key {
        key: String,
        pressed: bool,
    },
}

impl std::fmt::Debug for InputKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Motion { .. } => "InputKind::Motion",
            Self::Button { .. } => "InputKind::Button",
            Self::Scroll { .. } => "InputKind::Scroll",
            Self::Key { .. } => "InputKind::Key",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InterventionSource {
    Evdev,
    XInput2,
    Win32LowLevelHook,
    QuartzEventTap,
    Fake,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterventionCapability {
    pub source: InterventionSource,
    pub relinquishment_bound: std::time::Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub capture: bool,
    pub capture_exclusion: bool,
    pub input_injection: bool,
    pub physical_input_monitoring: bool,
    /// Requires proof of physical origin and exclusive chord consumption.
    #[serde(default)]
    pub keyboard_confirmation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intervention: Option<InterventionCapability>,
}

/// Evidence for the selected native compositor only. XWayland capabilities
/// and a configured opt-in cannot supply a missing proof.
#[cfg(all(target_os = "linux", feature = "wayland"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct WaylandEvidence {
    pub clean_exclusion: bool,
    pub live_takeover: Option<InterventionCapability>,
    pub compositor_authorized: bool,
    pub pointer_verified: bool,
    pub release_verified: bool,
    pub hold_verified: bool,
    pub trusted_presentation: bool,
    pub physical_approval: bool,
    pub focus_and_hit_ownership: bool,
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
impl WaylandEvidence {
    pub fn capabilities(self, wayland_input: bool) -> Capabilities {
        let intervention = self
            .live_takeover
            .filter(|proof| proof.source == InterventionSource::Evdev);
        Capabilities {
            capture: true,
            capture_exclusion: self.clean_exclusion,
            physical_input_monitoring: intervention.is_some(),
            intervention,
            input_injection: wayland_input
                && intervention.is_some()
                && self.compositor_authorized
                && self.pointer_verified
                && self.release_verified,
            keyboard_confirmation: false,
        }
    }

    pub fn supports_hold(self, wayland_input: bool) -> bool {
        self.capabilities(wayland_input).input_injection && self.hold_verified
    }

    pub fn supports_confirmation(self, wayland_input: bool) -> bool {
        self.capabilities(wayland_input).input_injection
            && self.clean_exclusion
            && self.trusted_presentation
            && self.physical_approval
            && self.focus_and_hit_ownership
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub observation_id: u64,
    pub started_at: Instant,
    pub completed_at: Instant,
}

#[derive(Debug, Error)]
pub enum DesktopError {
    #[error("Desktop unavailable: {0}")]
    Unavailable(String),
    #[error("Observation {0} no longer matches the display geometry")]
    StaleObservation(u64),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("{0:?}")]
    Preflight(crate::control::RefusalCode),
    #[error("Desktop operation cancelled")]
    Cancelled,
    #[error("Desktop operation failed: {0}")]
    Backend(String),
}
