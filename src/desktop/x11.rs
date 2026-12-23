//! Linux X11 backend. The capture connection never selects global events.
//! Each event subscriber has its own XI2 connection and lifetime.

mod capture;
mod events;
pub(crate) mod keyboard;
mod windows;

use std::{ffi::OsString, sync::Mutex};

use x11rb::{
    connection::Connection,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{self, AtomEnum, ConnectionExt as _, KeyButMask, Window},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

use super::*;

pub(crate) use events::PILL_ATOM;
pub(crate) const CANVAS_ATOM: &[u8] = b"_DESKDIVE_CANVAS";
pub(crate) const PANEL_ATOM: &[u8] = b"_DESKDIVE_PANEL";
pub use events::XInputSources;

type XResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn backend(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Backend(error.to_string())
}

/// Acknowledged by the HUD thread after hiding (true) or restoring (false).
pub(crate) type HideHook = Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>;

#[derive(Clone, PartialEq, Eq)]
struct ScreenKey {
    display: OsString,
    screen: usize,
    root: Window,
}

impl ScreenKey {
    fn new(screen: usize, root: Window) -> Self {
        Self {
            display: std::env::var_os("DISPLAY").unwrap_or_default(),
            screen,
            root,
        }
    }

    // Never hold the registry lock across X requests or a callback to the HUD.
    fn huds(&self) -> HudSnapshot {
        let registry = HUD.lock().unwrap();
        HudSnapshot {
            latest_id: registry.latest_id,
            windows: registry
                .windows
                .iter()
                .filter(|w| w.screen.key == *self)
                .cloned()
                .collect(),
        }
    }
}

struct HudScreen {
    key: ScreenKey,
    stack: Mutex<HudStack>,
}

#[derive(Default)]
struct HudStack {
    hidden: Vec<u64>,
    order: Vec<(u64, Window)>,
}

impl HudStack {
    fn release(&mut self, id: u64) {
        self.hidden.retain(|&owner| owner != id);
        if self.hidden.is_empty() {
            self.order.clear();
        }
    }
}

#[derive(Clone)]
struct HudWindows {
    screen: Arc<HudScreen>,
    id: u64,
    epoch: u64,
    canvas: Window,
    pill: Window,
    panel: Option<Window>,
    visible: bool,
    composited: bool,
    hook: HideHook,
}

impl HudWindows {
    // Registration covers the entire lifetime of each XID, including the
    // intervals when the Quick Panel is closed or being mapped.
    fn surfaces(&self) -> impl Iterator<Item = Window> {
        [self.canvas, self.pill].into_iter().chain(self.panel)
    }
}

struct HudSnapshot {
    latest_id: u64,
    windows: Vec<HudWindows>,
}

impl HudSnapshot {
    fn owner(&self, window: Window) -> Option<u64> {
        self.windows
            .iter()
            .find(|h| h.visible && h.surfaces().any(|w| w == window))
            .map(|h| h.id)
    }

    fn same_registrations(&self, other: &Self) -> bool {
        // Also catch a registration created and dropped within a single frame.
        self.latest_id == other.latest_id
            && self
                .windows
                .iter()
                .map(|w| w.id)
                .eq(other.windows.iter().map(|w| w.id))
    }

    fn matches(&self, other: &Self) -> bool {
        self.same_registrations(other)
            && self
                .windows
                .iter()
                .zip(&other.windows)
                .all(|(a, b)| a.epoch == b.epoch)
    }
}

static HUD: Mutex<HudSnapshot> = Mutex::new(HudSnapshot {
    latest_id: 0,
    windows: Vec::new(),
});

/// Dropping an old surface must never unregister its replacement.
pub(crate) struct HudRegistration {
    id: u64,
    screen: Arc<HudScreen>,
}

impl HudRegistration {
    pub(crate) fn new(
        screen: usize,
        root: Window,
        canvas: Window,
        pill: Window,
        panel: Option<Window>,
        compositor: bool,
        hook: HideHook,
    ) -> Self {
        let key = ScreenKey::new(screen, root);
        let mut registry = HUD.lock().unwrap();
        registry.latest_id += 1;
        let id = registry.latest_id;
        let screen = registry
            .windows
            .iter()
            .find(|w| w.screen.key == key)
            .map(|w| w.screen.clone())
            .unwrap_or_else(|| {
                Arc::new(HudScreen {
                    key,
                    stack: Mutex::default(),
                })
            });
        registry.windows.push(HudWindows {
            screen: screen.clone(),
            id,
            epoch: 0,
            canvas,
            pill,
            panel,
            visible: false,
            composited: compositor,
            hook,
        });
        Self { id, screen }
    }

    // Work can hide one HUD before capture asks the other workers to hide.
    // Only the first physical unmap still has the complete server stack.
    pub(crate) fn before_unmap(&self, conn: &RustConnection) -> XResult<()> {
        let mut stack = self.screen.stack.lock().unwrap();
        if stack.hidden.is_empty() {
            let huds = self.screen.key.huds();
            stack.order = conn
                .query_tree(self.screen.key.root)?
                .reply()?
                .children
                .into_iter()
                .filter_map(|w| huds.owner(w).map(|id| (id, w)))
                .collect();
        }
        if !stack.hidden.contains(&self.id) {
            stack.hidden.push(self.id);
        }
        Ok(())
    }

    pub(crate) fn after_remap(&self, conn: &RustConnection) -> XResult<()> {
        let mut stack = self.screen.stack.lock().unwrap();
        if stack.hidden.is_empty() {
            return Ok(());
        }
        let huds = self.screen.key.huds();
        if !stack.hidden.contains(&self.id) {
            if !stack.order.iter().any(|(owner, _)| *owner == self.id) {
                // A newly mapped HUD belongs above the original snapshot.
                if let Some(hud) = huds.windows.iter().find(|h| h.id == self.id) {
                    stack.order.extend(hud.surfaces().map(|w| (self.id, w)));
                }
            }
        } else if stack.hidden.as_slice() == [self.id] {
            for &(id, window) in &stack.order {
                // A retired worker's XIDs may already belong to a replacement.
                if huds.owner(window) == Some(id) {
                    conn.configure_window(
                        window,
                        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
                    )?
                    .check()?;
                }
            }
        }
        stack.release(self.id);
        Ok(())
    }

    fn update(&self, apply: impl FnOnce(&mut HudWindows)) {
        if let Some(hud) = HUD
            .lock()
            .unwrap()
            .windows
            .iter_mut()
            .find(|h| h.id == self.id)
        {
            apply(hud);
            hud.epoch += 1;
        }
    }

    pub(crate) fn visible(&self, visible: bool) {
        self.update(|h| h.visible = visible);
    }

    pub(crate) fn changed(&self) {
        self.update(|_| {});
    }

    pub(crate) fn compositor(&self, present: bool) {
        // Losing the compositor after a guarded Hide must force a real hide.
        self.update(|h| h.composited |= present);
    }
}

impl Drop for HudRegistration {
    fn drop(&mut self) {
        self.screen.stack.lock().unwrap().release(self.id);
        HUD.lock().unwrap().windows.retain(|w| w.id != self.id);
    }
}

// Keep RandR names usable by monitor_id and the HUD. A name can be reused
// after a reconfiguration, even when the new output has identical geometry.
#[derive(Default)]
struct Topology {
    monitors: Vec<MonitorInfo>,
    timestamp: Option<u32>,
    since: Option<Instant>,
}

#[derive(Clone)]
pub struct X11Desktop {
    core: Arc<DesktopCore>,
    conn: Arc<RustConnection>,
    root: Window,
    screen: usize,
    xkb: bool,
    pressed: Arc<Mutex<PressedKeys<u8>>>,
    topology: Arc<Mutex<Topology>>,
    capture: Arc<Mutex<capture::Capture>>,
    capabilities: Capabilities,
    semantics: Option<Arc<semantic::SemanticCoordinator>>,
}

impl X11Desktop {
    pub fn new() -> Result<Self, DesktopError> {
        let (conn, screen) =
            x11rb::connect(None).map_err(|e| DesktopError::Unavailable(e.to_string()))?;
        let conn = Arc::new(conn);
        let root = conn.setup().roots[screen].root;
        let capture = capture::Capture::new(&conn, screen).map_err(backend)?;
        let xkb = keyboard::enable_xkb(&conn);
        let monitoring = events::XInputSources::query(&conn).is_ok();
        let capabilities = Capabilities {
            capture: true,
            capture_exclusion: true, // redirected sources or a synchronized hide
            input_injection: conn
                .xtest_get_version(2, 2)
                .is_ok_and(|v| v.reply().is_ok()),
            physical_input_monitoring: monitoring,
            keyboard_confirmation: false,
            intervention: monitoring.then_some(crate::desktop::InterventionCapability {
                source: crate::desktop::InterventionSource::XInput2,
                relinquishment_bound: std::time::Duration::from_millis(100),
            }),
        };
        Ok(Self {
            core: Arc::default(),
            conn,
            root,
            screen,
            xkb,
            pressed: Arc::default(),
            topology: Arc::default(),
            capture: Arc::new(Mutex::new(capture)),
            capabilities,
            semantics: semantic::platform(Instant::now()).map(Arc::new),
        })
    }

    /// Reports the effective transport, including fallback after an SHM failure.
    pub fn uses_shm(&self) -> bool {
        self.capture.lock().unwrap().uses_shm()
    }

    fn displays(&self) -> XResult<Vec<MonitorInfo>> {
        let conn = &*self.conn;
        let mut monitors = Vec::new();
        let mut timestamp = None;
        if let Ok(cookie) = conn.randr_get_monitors(self.root, true)
            && let Ok(reply) = cookie.reply()
        {
            timestamp = Some(reply.timestamp);
            for m in reply.monitors {
                let name = conn.get_atom_name(m.name)?.reply()?.name;
                monitors.push(MonitorInfo {
                    id: String::from_utf8_lossy(&name).into_owned(),
                    bounds: Rect {
                        x: m.x.into(),
                        y: m.y.into(),
                        width: m.width.into(),
                        height: m.height.into(),
                    },
                    scale_factor: scale(
                        m.width,
                        m.width_in_millimeters,
                        m.height,
                        m.height_in_millimeters,
                    ),
                    primary: m.primary,
                    work_area: None,
                });
            }
        }
        if monitors.is_empty() {
            let geom = conn.get_geometry(self.root)?.reply()?;
            let s = &conn.setup().roots[self.screen];
            monitors.push(MonitorInfo {
                id: self.root.to_string(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: geom.width.into(),
                    height: geom.height.into(),
                },
                scale_factor: scale(
                    geom.width,
                    s.width_in_millimeters.into(),
                    geom.height,
                    s.height_in_millimeters.into(),
                ),
                primary: true,
                work_area: None,
            });
        }
        if !monitors.iter().any(|m| m.primary) {
            monitors[0].primary = true;
        }
        let mut topology = self.topology.lock().unwrap();
        if topology.timestamp != timestamp || topology.monitors != monitors {
            topology.timestamp = timestamp;
            topology.monitors.clone_from(&monitors);
            topology.since = Some(Instant::now());
        }
        Ok(monitors)
    }

    fn windows(&self) -> WindowQuery<'_> {
        WindowQuery {
            conn: &self.conn,
            root: self.root,
        }
    }
}

// Semantic-only observations need the same client identity without initializing
// capture, keyboard state or input monitoring.
struct WindowQuery<'a> {
    conn: &'a RustConnection,
    root: Window,
}

#[cfg(any(feature = "tray", feature = "wayland"))]
pub(super) async fn foreground(excluded_apps: &[String]) -> Option<(WindowIdentity, Rect)> {
    let apps = excluded_apps.to_vec();
    tokio::task::spawn_blocking(move || {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let windows = WindowQuery {
            conn: &conn,
            root: conn.setup().roots[screen].root,
        };
        let (info, identity) = windows.focused(&apps, false).ok()??;
        Some((identity, info.bounds?))
    })
    .await
    .ok()?
}

impl WindowQuery<'_> {
    fn focused(
        &self,
        apps: &[String],
        read_title: bool,
    ) -> XResult<Option<(WindowInfo, WindowIdentity)>> {
        let conn = self.conn;
        let atom =
            |name: &[u8]| -> XResult<u32> { Ok(conn.intern_atom(true, name)?.reply()?.atom) };
        let property_reply = |id, name: u32| -> XResult<Option<xproto::GetPropertyReply>> {
            if name == x11rb::NONE {
                return Ok(None);
            }
            Ok(Some(
                conn.get_property(false, id, name, AtomEnum::ANY, 0, 4096)?
                    .reply()?,
            ))
        };
        let Some(mut id) = self.focus_id()? else {
            return Ok(None);
        };
        // Normalize focused child widgets to their managed _NET_CLIENT_LIST
        // top-level client XID so post-activation ID verification matches
        // list_windows(), even when a focus child carries its own title or WM_CLASS.
        let managed_clients = match self.client_list() {
            Ok(Some(ids)) => ids,
            Ok(None) | Err(DesktopError::Unavailable(_)) => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let mut normalized_to_client = false;
        if !managed_clients.is_empty() {
            let mut cursor = id;
            while cursor > 1 && cursor != self.root {
                if managed_clients.contains(&cursor) {
                    id = cursor;
                    normalized_to_client = true;
                    break;
                }
                let parent = conn.query_tree(cursor)?.reply()?.parent;
                if parent == cursor {
                    break;
                }
                cursor = parent;
            }
        }
        let net_name = if read_title {
            atom(b"_NET_WM_NAME")?
        } else {
            x11rb::NONE
        };
        while id > 1 && id != self.root {
            // Child widgets often own keyboard focus. Walk up to their client
            // when _NET_CLIENT_LIST did not already identify a managed ancestor.
            let mut title = property_reply(id, net_name)?
                .as_ref()
                .and_then(decode_text_property);
            if read_title && title.is_none() {
                title = property_reply(id, AtomEnum::WM_NAME.into())?
                    .as_ref()
                    .and_then(decode_text_property);
            }
            let (instance, class) = self.wm_class(id)?;
            if class
                .iter()
                .chain(&instance)
                .any(|name| semantic::app_excluded(apps, || Some(name)))
            {
                return Ok(None);
            }
            let app = class.or(instance);
            if !normalized_to_client && title.is_none() && app.is_none() {
                let parent = conn.query_tree(id)?.reply()?.parent;
                if parent > 1 && parent != self.root {
                    id = parent;
                    continue;
                }
            }
            return Ok(Some((
                WindowInfo {
                    editable: None, // WM_CLASS identifies the client, not its focused widget.
                    id: id.to_string(),
                    title: title.unwrap_or_default(),
                    app: app.clone(),
                    bounds: Some(self.window_bounds(id)?),
                },
                self.client_identity(id, app),
            )));
        }
        Ok(None)
    }
}

impl X11Desktop {
    fn enumerate_windows(&self) -> Result<Vec<FocusCandidate>, DesktopError> {
        let conn = &*self.conn;
        let intern = |name: &[u8]| -> Result<u32, DesktopError> {
            Ok(conn
                .intern_atom(true, name)
                .map_err(backend)?
                .reply()
                .map_err(backend)?
                .atom)
        };
        let Some(clients) = self.windows().client_list()? else {
            return Err(DesktopError::Unavailable(
                "X11 window list (_NET_CLIENT_LIST) is unavailable".into(),
            ));
        };
        if clients.is_empty() {
            return Ok(Vec::new());
        }

        let net_wm_name = intern(b"_NET_WM_NAME")?;
        let pill_atom = intern(PILL_ATOM)?;
        let wm_name_atom: u32 = AtomEnum::WM_NAME.into();
        let wm_class_atom: u32 = AtomEnum::WM_CLASS.into();

        // Pipeline per-window property queries across all managed clients.
        let mut requests = Vec::with_capacity(clients.len());
        for client in clients {
            let net_name = (net_wm_name != x11rb::NONE)
                .then(|| conn.get_property(false, client, net_wm_name, AtomEnum::ANY, 0, 4096))
                .transpose()
                .map_err(backend)?;
            let wm_name = conn
                .get_property(false, client, wm_name_atom, AtomEnum::ANY, 0, 4096)
                .map_err(backend)?;
            let wm_class = conn
                .get_property(false, client, wm_class_atom, AtomEnum::ANY, 0, 4096)
                .map_err(backend)?;
            let pill = (pill_atom != x11rb::NONE)
                .then(|| conn.get_property(false, client, pill_atom, AtomEnum::CARDINAL, 0, 1))
                .transpose()
                .map_err(backend)?;
            requests.push((client, net_name, wm_name, wm_class, pill));
        }

        let mut candidates = Vec::with_capacity(requests.len());
        for (client, net_name, wm_name, wm_class, pill) in requests {
            if let Some(pill_cookie) = pill {
                let Some(pill_reply) = skip_missing_window(pill_cookie.reply())? else {
                    continue;
                };
                if pill_reply.value32().and_then(|mut v| v.next()) == Some(1) {
                    continue;
                }
            }
            let mut title = if let Some(net_cookie) = net_name {
                let Some(reply) = skip_missing_window(net_cookie.reply())? else {
                    continue;
                };
                decode_text_property(&reply)
            } else {
                None
            };
            let Some(wm_name_reply) = skip_missing_window(wm_name.reply())? else {
                continue;
            };
            if title.is_none() {
                title = decode_text_property(&wm_name_reply);
            }
            let Some(wm_class_reply) = skip_missing_window(wm_class.reply())? else {
                continue;
            };
            let Some(title) = title.filter(|value| !value.trim().is_empty()) else {
                continue;
            };
            let (instance, class) = windows::parse_class(&wm_class_reply);
            candidates.push(FocusCandidate {
                id: client.to_string(),
                title,
                app: instance,
                class,
            });
        }
        Ok(candidates)
    }

    fn send_button(&self, detail: u8, pressed: bool) -> Result<(), DesktopError> {
        let event = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(event, detail, 0, self.root, 0, 0, 0)
            .map_err(backend)?
            .check()
            .map_err(backend)
    }
}

fn decode_text_property(reply: &xproto::GetPropertyReply) -> Option<String> {
    if reply.format != 8 || reply.value.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&reply.value)
        .trim_end_matches('\0')
        .to_owned();
    (!text.is_empty()).then_some(text)
}

fn skip_missing_window<T>(
    result: Result<T, x11rb::errors::ReplyError>,
) -> Result<Option<T>, DesktopError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(x11rb::errors::ReplyError::X11Error(x))
            if x.error_kind == x11rb::protocol::ErrorKind::Window =>
        {
            Ok(None)
        }
        Err(err) => Err(backend(err)),
    }
}

fn scale(w: u16, mm_w: u32, h: u16, mm_h: u32) -> f64 {
    match (mm_w, mm_h) {
        (0, 0) => 1.0,
        (0, _) => f64::from(h) * 25.4 / (f64::from(mm_h) * 96.0),
        (_, _) => f64::from(w) * 25.4 / (f64::from(mm_w) * 96.0),
    }
}

impl Driver for X11Desktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }
    fn supports_bounded_hold(&self) -> bool {
        true
    }
    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        // Continuous playback already has a published observation. Only the
        // effect edge, below, needs to refresh it before dispatch.
        if <dyn DesktopBackend>::sample_timing() {
            return Ok(self.topology.lock().unwrap().monitors.clone());
        }
        self.displays().map_err(backend)
    }
    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        self.capture
            .lock()
            .unwrap()
            .grab(&self.conn, bounds)
            .map_err(|err| {
                err.downcast::<DesktopError>()
                    .map(|e| *e)
                    .unwrap_or_else(backend)
            })
    }
    fn probe_app_exclusion(&self, source: Rect, excluded_apps: &[String]) -> AppCoverage {
        self.coverage(source, excluded_apps)
            .unwrap_or(AppCoverage::Uncertain)
    }
    fn preflight_target<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        let desktop = self.clone();
        let target = target.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || desktop.check_target(&target))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(CheckResult::Unavailable)
        })
    }
    fn active_window(
        &self,
        apps: &[String],
    ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
        // A focused client can disappear between GetInputFocus and GetProperty.
        self.windows().focused(apps, true).or_else(|e| {
            if matches!(e.downcast_ref::<x11rb::errors::ReplyError>(),
                Some(x11rb::errors::ReplyError::X11Error(x)) if x.error_kind == x11rb::protocol::ErrorKind::Window)
            { Ok(None) } else { Err(backend(e)) }
        })
    }
    async fn text_entry_evidence(&self) -> Result<TextEntryEvidence, DesktopError> {
        use semantic::SemanticProvider;
        let Some(provider) = &self.semantics else {
            return Ok(TextEntryEvidence::Unavailable);
        };
        let desktop = self.clone();
        let mut before = None;
        let probe = async {
            // Protected can use this XID immediately. Clear requires AT-SPI
            // to verify it again, even for windows of the same process.
            before = tokio::task::spawn_blocking(move || desktop.windows().focused(&[], false))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .map(|(_, identity)| identity);
            provider.focused_entry().await
        };
        let result = tokio::time::timeout(crate::subprocess::STATELESS_TIMEOUT, probe).await;
        Ok(match result {
            Ok(Ok(entry)) if entry.sample.state == EntryState::Protected => {
                TextEntryEvidence::Protected.sampled_in(entry.window.or(before))
            }
            Ok(Ok(entry))
                if entry.sample.state == EntryState::Clear
                    && before.is_some()
                    && before == entry.window =>
            {
                TextEntryEvidence::Clear.sampled_in(entry.window)
            }
            _ => TextEntryEvidence::Unavailable.sampled_in(before),
        })
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let p = self
            .conn
            .query_pointer(self.root)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        Ok(p.same_screen.then_some((
            p.root_x.into(),
            p.root_y.into(),
            p.mask.contains(KeyButMask::BUTTON1),
            p.mask.contains(KeyButMask::BUTTON3),
        )))
    }
    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let pixel =
            |v| i16::try_from(v).map_err(|_| DesktopError::InvalidInput(format!("XTest {v}")));
        self.conn
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                0,
                self.root,
                pixel(x)?,
                pixel(y)?,
                0,
            )
            .map_err(backend)?
            .check()
            .map_err(backend)
    }
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        self.send_button(
            match button {
                MouseButton::Left => 1,
                MouseButton::Middle => 2,
                MouseButton::Right => 3,
            },
            pressed,
        )
    }
    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        let button = if delta > 0 { 4 } else { 5 };
        self.send_button(button, true)?;
        self.send_button(button, false)
    }
    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        keyboard::key(self, key, pressed)
    }
    fn button_needs_release(&self, _: MouseButton) -> bool {
        // Loss of the checked XTest reply does not prove the down failed.
        true
    }
    fn hit_test(&self, point: (i32, i32), foreground: &WindowIdentity) -> Option<WindowIdentity> {
        let client = foreground.id.parse().ok()?;
        self.hits(client, point).ok()?.then(|| foreground.clone())
    }
    fn key_needs_release(&self, key: &str) -> bool {
        self.pressed.lock().unwrap().held(key)
    }
    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        keyboard::type_text(&self.conn, self.root, text)
            .await
            .map_err(backend)
    }
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        events::subscribe(self.clone())
    }
    fn caps(&self) -> Capabilities {
        self.capabilities
    }
    async fn list_windows(&self) -> Result<Option<Vec<FocusCandidate>>, DesktopError> {
        let desktop = self.clone();
        tokio::task::spawn_blocking(move || desktop.enumerate_windows())
            .await
            .map_err(|err| DesktopError::Backend(err.to_string()))?
            .map(Some)
    }
    async fn focus_window_by_id(&self, id: &str) -> Result<bool, DesktopError> {
        let target = crate::desktop::focus::format_wmctrl_window_id(id);
        let status = tokio::process::Command::new("wmctrl")
            .args(["-i", "-a", &target])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .status()
            .await
            .map_err(|err| DesktopError::Unavailable(err.to_string()))?;
        if !status.success() {
            return Err(DesktopError::Backend(format!(
                "focus_window failed: {status}"
            )));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{Overlay, OverlayShape, PillState, Scene, X11Overlay};
    use x11rb::{
        protocol::{
            Event,
            composite::{ConnectionExt as _, Redirect},
            shape::{ConnectionExt as _, SK, SO},
            xproto::{
                ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
                CreateGCAux, CreateWindowAux, EventMask, MapState, PropMode, Rectangle,
                WindowClass,
            },
        },
        wrapper::ConnectionExt as _,
    };

    #[test]
    fn registration_follows_its_screen_and_epoch() {
        let key = ScreenKey::new(17, 42);
        let register =
            |canvas| HudRegistration::new(17, 42, canvas, 4, None, false, Arc::new(|_| Ok(())));
        let old = register(1);
        old.visible(true);
        let active = register(2);
        let both = key.huds();
        assert_eq!(both.windows.len(), 2);
        assert!(both.windows[0].visible && !both.windows[1].visible);
        drop(old);
        let before = key.huds();
        assert!(!both.same_registrations(&before));
        assert_eq!(before.windows[0].canvas, 2);
        assert!(ScreenKey::new(18, 42).huds().windows.is_empty());
        active.visible(true);
        active.compositor(true);
        active.compositor(false);
        let current = key.huds();
        assert!(current.windows[0].visible && current.windows[0].composited);
        assert!(before.same_registrations(&current));
        assert!(!before.matches(&current));
        // A short-lived replacement may map and close within one readback.
        drop(register(3));
        assert!(!current.same_registrations(&key.huds()));
        drop(active);
        assert!(key.huds().windows.is_empty());
    }

    const CHILD: &str = "DESKDIVE_XVFB_COMPOSITE_CHILD";

    // Never claim a compositor selection or redirect windows on the user's display.
    fn run_xvfb(test: &str, mode: &str, options: &str) -> XResult<()> {
        let (_display_lock, mut xvfb) = crate::xvfb::command("152")?;
        let status = xvfb
            .args(["-s", &format!("-screen 0 640x240x24 {options}")])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                &format!("desktop::x11::tests::{test}"),
                "--nocapture",
            ])
            .env(CHILD, mode)
            .status();
        if matches!(&status, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            eprintln!("Skipping X11 capture test because xvfb-run is unavailable.");
            return Ok(());
        }
        assert!(status?.success(), "X11 capture with {mode}");
        Ok(())
    }

    #[tokio::test]
    async fn isolated_xvfb_composite_capture() -> XResult<()> {
        if let Ok(mode) = std::env::var(CHILD) {
            return composited_session(mode == "shm").await;
        }
        let test = "isolated_xvfb_composite_capture";
        run_xvfb(test, "shm", "+extension MIT-SHM")?;
        run_xvfb(test, "get-image", "-extension MIT-SHM")
    }

    const BOUNDS: Rect = Rect {
        x: 0,
        y: 0,
        width: 640,
        height: 240,
    };
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];

    fn client(c: &RustConnection, parent: Window, class: &[u8]) -> XResult<Window> {
        let id = c.generate_id()?;
        c.create_window(
            0,
            id,
            parent,
            0,
            0,
            200,
            140,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        if !class.is_empty() {
            c.change_property8(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                class,
            )?
            .check()?;
        }
        c.map_window(id)?.check()?;
        Ok(id)
    }

    async fn target(
        d: &X11Desktop,
        id: Window,
        anchor: Option<(i32, i32)>,
    ) -> XResult<TargetBinding> {
        d.conn
            .set_input_focus(xproto::InputFocus::PARENT, id, x11rb::CURRENT_TIME)?
            .check()?;
        let obs = d.observe(Default::default()).await?;
        let binding = d.binding().reference;
        let w = obs.active_window.unwrap();
        let foreground = WindowIdentity {
            id: w.id,
            app: w.app,
            process_id: None,
            lifetime: None,
        };
        Ok(TargetBinding {
            observation: ObservationRef {
                surface_id: binding.surface_id,
                observation_id: obs.observation_id.try_into()?,
            },
            evidence: SurfaceEvidence {
                binding,
                topology_revision: 1,
                layout_revision: 1,
                source_revision: d.source_revision(obs.observation_id),
                geometry: d.window_geometry(obs.observation_id),
                hit: anchor.map(|_| foreground.clone()),
                foreground: Some(foreground),
            },
            anchor,
        })
    }

    #[tokio::test]
    async fn isolated_xvfb_app_coverage() -> XResult<()> {
        use AppCoverage::{Covered, Excluded, Uncertain};
        if std::env::var_os(CHILD).is_none() {
            return run_xvfb("isolated_xvfb_app_coverage", "coverage", "");
        }
        let d = X11Desktop::new()?;
        let c = &d.conn;
        let apps = ["Private".to_owned()];
        let left = Rect {
            width: 320,
            ..BOUNDS
        };
        let frame = client(c, d.root, b"")?;
        let app = client(c, frame, b"editor\0Public\0")?;
        let list = c.intern_atom(false, b"_NET_CLIENT_LIST")?.reply()?.atom;
        c.change_property32(PropMode::REPLACE, d.root, list, AtomEnum::WINDOW, &[app])?
            .check()?;
        let popup = shaped_popup(c, d.root)?;
        let seq = c.get_input_focus()?.sequence_number();
        assert_eq!(d.app_coverage(left, &[]), Covered);
        assert_eq!(c.get_input_focus()?.sequence_number(), seq + 1);
        assert_eq!(d.app_coverage(left, &apps), Uncertain);
        c.change_property8(
            PropMode::REPLACE,
            popup,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"truncated",
        )?
        .check()?;
        assert_eq!(d.app_coverage(left, &apps), Uncertain);
        c.change_property8(
            PropMode::REPLACE,
            popup,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"menu\0PRIVATE\0",
        )?
        .check()?;
        assert_eq!(d.app_coverage(left, &apps), Excluded);
        c.configure_window(popup, &ConfigureWindowAux::new().x(320))?
            .check()?;
        assert_eq!(d.app_coverage(left, &apps), Covered);
        assert_eq!(d.app_coverage(BOUNDS, &apps), Excluded);
        d.configure_exclusions(&apps)?;
        assert!(d.observe(Default::default()).await.is_err());
        assert!(d.observe_passive(Default::default()).await.is_err());
        assert!(d.core.metadata().is_empty());
        c.unmap_window(popup)?.check()?;
        assert_eq!(d.app_coverage(BOUNDS, &apps), Covered);
        c.change_property8(
            PropMode::REPLACE,
            app,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"editor\0Private\0",
        )?
        .check()?;
        assert_eq!(d.app_coverage(left, &apps), Excluded);
        Ok(())
    }

    #[tokio::test]
    async fn isolated_xvfb_preflight_at_anchor() -> XResult<()> {
        use CheckResult::{Changed, Matched, Unavailable};
        if std::env::var_os(CHILD).is_none() {
            return run_xvfb("isolated_xvfb_preflight_at_anchor", "preflight", "");
        }
        let d = X11Desktop::new()?;
        let c = &d.conn;
        let frame = client(c, d.root, b"")?;
        let app = client(c, frame, b"editor\0Editor\0")?;
        let pin = target(&d, app, Some((50, 30))).await?;
        // The pointer is deliberately away from the intended press.
        d.move_to(400, 180)?;
        let seq = c.get_input_focus()?.sequence_number();
        <dyn DesktopBackend>::with_sample_timing(async {
            assert_eq!(d.monitors().unwrap()[0].bounds, BOUNDS);
        })
        .await;
        assert_eq!(c.get_input_focus()?.sequence_number(), seq + 1);
        let child = client(c, app, b"widget\0Widget\0")?;
        c.set_input_focus(xproto::InputFocus::PARENT, child, x11rb::CURRENT_TIME)?
            .check()?;
        assert_eq!(d.preflight(&pin).await, Matched);
        let popup = shaped_popup(c, d.root)?;
        assert_eq!(d.preflight(&pin).await, Changed);
        let button = crate::control::HeldGroup::Button {
            button: MouseButton::Left,
            anchor: NormPoint::from_pixel(BOUNDS, 50, 30)?,
        };
        assert!(matches!(
            d.press_group(button.clone(), pin.clone(), CancellationToken::new())
                .await,
            Err(DesktopError::Preflight(
                crate::control::RefusalCode::StaleTarget
            ))
        ));
        assert!(!d.pointer()?.unwrap().2);
        c.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, popup, 0, 0, &[])?
            .check()?;
        assert_eq!(d.preflight(&pin).await, Matched, "click-through overlay");
        d.press_group(button, pin.clone(), CancellationToken::new())
            .await?;
        assert!(d.pointer()?.unwrap().2);
        d.release_all_inputs().await?;
        assert!(!d.pointer()?.unwrap().2);
        let mut focus_only = pin.clone();
        focus_only.anchor = None;
        focus_only.evidence.hit = None;
        assert_eq!(d.preflight(&focus_only).await, Matched);
        c.destroy_window(popup)?.check()?;
        let mut missing = pin.clone();
        missing.evidence.hit = None;
        assert_eq!(d.preflight(&missing).await, Unavailable);
        c.configure_window(frame, &ConfigureWindowAux::new().x(10))?
            .check()?;
        assert_eq!(d.preflight(&pin).await, Changed);
        c.configure_window(frame, &ConfigureWindowAux::new().x(0))?
            .check()?;
        assert_eq!(d.preflight(&pin).await, Matched);
        let replacement = client(c, d.root, b"editor\0Editor\0")?;
        c.set_input_focus(xproto::InputFocus::PARENT, replacement, x11rb::CURRENT_TIME)?
            .check()?;
        assert_eq!(d.preflight(&focus_only).await, Changed);
        c.set_input_focus(xproto::InputFocus::PARENT, app, x11rb::CURRENT_TIME)?
            .check()?;
        c.destroy_window(replacement)?.check()?;
        assert_eq!(d.preflight(&pin).await, Matched);
        {
            let mut topology = d.topology.lock().unwrap();
            topology.timestamp = Some(topology.timestamp.unwrap_or_default().wrapping_add(1));
        }
        assert_eq!(d.preflight(&pin).await, Changed);
        Ok(())
    }

    #[tokio::test]
    async fn isolated_xvfb_hold_release_after_remap() -> XResult<()> {
        use crate::control::{HeldGroup, HeldKeys, Modifier};
        if std::env::var_os(CHILD).is_none() {
            return run_xvfb("isolated_xvfb_hold_release_after_remap", "hold", "");
        }
        let d = X11Desktop::new()?;
        let c = &d.conn;
        let app = client(c, d.root, b"editor\0Editor\0")?;
        let pin = target(&d, app, None).await?;
        let group = |key: &str| HeldGroup::Keys {
            keys: HeldKeys::One([key.to_owned()]),
            modifier: Some(Modifier::Control),
        };
        assert!(d.supports_hold());
        let initial = c.query_keymap()?.reply()?.keys;
        d.press_group(group("a"), pin.clone(), CancellationToken::new())
            .await?;
        assert!(d.key_needs_release("a") && d.key_needs_release("ctrl"));
        let held = c.query_keymap()?.reply()?.keys;
        assert_ne!(held, initial);
        let a = *d.pressed.lock().unwrap().strokes().last().unwrap();
        let map = c.get_keyboard_mapping(a, 1)?.reply()?;
        assert_eq!(map.keysyms[0], 'a' as u32);
        assert_ne!(held[usize::from(a / 8)] & (1 << (a % 8)), 0);
        c.change_keyboard_mapping(1, a, map.keysyms_per_keycode, &vec![0; map.keysyms.len()])?
            .check()?;
        d.clone().release_all_inputs().await?;
        assert!(!d.key_needs_release("a") && !d.key_needs_release("ctrl"));
        assert_eq!(c.query_keymap()?.reply()?.keys, initial);
        // A rejected second edge leaves the modifier available for Owner's
        // unconditional cleanup, including from a different driver clone.
        assert!(
            d.press_group(group("no-such-key"), pin, CancellationToken::new())
                .await
                .is_err()
        );
        assert!(d.key_needs_release("ctrl"));
        d.release_all_inputs().await?;
        assert_eq!(c.query_keymap()?.reply()?.keys, initial);
        assert!(d.held_inputs().unwrap().clear());
        Ok(())
    }

    #[tokio::test]
    async fn isolated_xvfb_xkb_group_and_xtest_f8() -> XResult<()> {
        use crate::control::{HeldGroup, HeldKeys};
        use futures::StreamExt;
        use x11rb::{connection::RequestConnection, protocol::xkb};
        if std::env::var_os(CHILD).is_none() {
            return run_xvfb("isolated_xvfb_xkb_group_and_xtest_f8", "xkb", "");
        }
        let d = X11Desktop::new()?;
        let c = &d.conn;
        let status = std::process::Command::new("setxkbmap")
            .args(["-layout", "us,de"])
            .status();
        if matches!(&status, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            eprintln!("Skipping grouped XKB test because setxkbmap is unavailable.");
            return Ok(());
        }
        assert!(status?.success());
        let mut events = d.events();
        let app = client(c, d.root, b"editor\0Editor\0")?;
        let pin = target(&d, app, None).await?;
        let initial = c.query_keymap()?.reply()?.keys;
        d.key("F8", true)?;
        d.key("F8", false)?;
        let group = HeldGroup::Keys {
            keys: HeldKeys::One(["y".into()]),
            modifier: None,
        };
        d.press_group(group.clone(), pin.clone(), CancellationToken::new())
            .await?;
        let first = c.query_keymap()?.reply()?.keys;
        assert_ne!(first, initial);
        c.send_trait_request_without_reply(xkb::LatchLockStateRequest {
            device_spec: xkb::ID::USE_CORE_KBD.into(),
            lock_group: true,
            group_lock: xkb::Group::M2,
            ..Default::default()
        })?
        .check()?;
        for pressed in [true, false, true, false] {
            let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.next())
                .await?
                .unwrap()?;
            assert_eq!(event.source, InputSource::Synthetic);
            assert_eq!(event.f8_edge(true), None);
            assert!(matches!(event.kind, InputKind::Key { pressed: p, .. } if pressed == p));
        }
        assert!(d.held_inputs().unwrap().clear());
        assert_eq!(c.query_keymap()?.reply()?.keys, initial);
        d.press_group(group, pin, CancellationToken::new()).await?;
        assert_ne!(
            c.query_keymap()?.reply()?.keys,
            first,
            "German Y must use a different code"
        );
        d.release_all_inputs().await?;
        assert_eq!(c.query_keymap()?.reply()?.keys, initial);
        Ok(())
    }

    #[test]
    fn gnome_blank_capture_distinguishes_portal_capture_from_visible_desktop_control() {
        let frame = RgbaImage::new(1, 1);
        let hint = X11Desktop::blank_capture_diagnostic(&frame, true).unwrap();
        assert!(hint.contains("capture only") && hint.contains("zwlr_layer_shell_v1"));
        assert!(hint.contains("terminal") && hint.contains("--session x11"));
    }

    #[tokio::test]
    async fn isolated_xvfb_plain_capture() -> XResult<()> {
        if std::env::var_os(CHILD).is_none() {
            return run_xvfb("isolated_xvfb_plain_capture", "plain", "");
        }
        let (c, _) = x11rb::connect(None)?;
        let desktop = X11Desktop::new()?;
        let clean = desktop.capture(BOUNDS)?;
        let lower = X11Overlay::new()?;
        let first = watch_hud(&c, &desktop, &lower).await?;
        verify_failed_hide(&c, &desktop, &first)?;
        let upper = X11Overlay::new()?;
        let huds = [first, watch_hud(&c, &desktop, &upper).await?];
        let before = hud_stack(&c, desktop.root, &huds)?;
        assert_eq!(before.last().copied(), huds[1].panel);

        lower.hide_for_capture().await?;
        for (hud, state) in huds.iter().zip([MapState::UNMAPPED, MapState::VIEWABLE]) {
            for window in hud.surfaces() {
                assert_eq!(c.get_window_attributes(window)?.reply()?.map_state, state);
            }
        }
        let observation = desktop.observe(CaptureRequest::default()).await?;
        lower.restore_after_capture().await?;
        assert_eq!(*observation.frame, clean);
        check_windows(&c, &huds, true)?;
        let after = hud_stack(&c, desktop.root, &huds)?;
        assert_eq!(after.last().copied(), huds[1].panel);
        assert_eq!(after, before);

        // A new HUD first shown during the hide belongs above both existing HUDs.
        lower.hide_for_capture().await?;
        let newest = X11Overlay::new()?;
        let third = watch_hud(&c, &desktop, &newest).await?;
        lower.restore_after_capture().await?;
        let mut expected = before;
        expected.extend([third.canvas, third.pill, third.panel.unwrap()]);
        let [first, second] = huds;
        assert_eq!(
            hud_stack(&c, desktop.root, &[first, second, third])?,
            expected
        );
        Ok(())
    }

    fn verify_failed_hide(
        c: &RustConnection,
        desktop: &X11Desktop,
        first: &HudWindows,
    ) -> XResult<()> {
        let (other, screen) = x11rb::connect(None)?;
        let root = desktop.root;
        let canvas = shaped_popup(&other, root)?;
        let pill = shaped_popup(&other, root)?;
        let panel = shaped_popup(&other, root)?;
        // The second owner fails while disarming input, before it can join
        // the shared unmap stack. Recovery restores input and raises its HUD.
        let transition = move |hide| -> XResult<()> {
            if hide {
                for window in [panel, x11rb::NONE] {
                    other
                        .shape_rectangles(
                            SO::SET,
                            SK::INPUT,
                            ClipOrdering::UNSORTED,
                            window,
                            0,
                            0,
                            &[],
                        )?
                        .check()?;
                }
            } else {
                other
                    .shape_mask(SO::SET, SK::INPUT, panel, 0, 0, x11rb::NONE)?
                    .check()?;
                other
                    .configure_window(
                        panel,
                        &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
                    )?
                    .check()?;
            }
            Ok(())
        };
        let hook = Arc::new(move |hide| transition(hide).map_err(|e| e.to_string()));
        let second = HudRegistration::new(screen, root, canvas, pill, Some(panel), false, hook);
        second.visible(true);
        c.configure_window(
            first.pill,
            &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
        )?
        .check()?;
        let before = c.query_tree(root)?.reply()?.children;
        assert!(desktop.capture(BOUNDS).is_err());
        // Preserve snapshot stack order when an existing owner failed before before_unmap.
        let lower_reg = HudRegistration {
            id: first.id,
            screen: HUD.lock().unwrap().windows[0].screen.clone(),
        };
        let second_clone = HudRegistration {
            id: second.id,
            screen: HUD.lock().unwrap().windows[1].screen.clone(),
        };
        lower_reg.before_unmap(c)?;
        second_clone.after_remap(c)?;
        lower_reg.after_remap(c)?;
        std::mem::forget((lower_reg, second_clone));
        check_windows(c, std::slice::from_ref(first), true)?;
        assert!(
            !c.shape_get_rectangles(panel, SK::INPUT)?
                .reply()?
                .rectangles
                .is_empty()
        );
        assert_eq!(c.query_tree(root)?.reply()?.children, before);
        Ok(())
    }

    async fn composited_session(shm: bool) -> XResult<()> {
        let (c, screen) = x11rb::connect(None)?;
        let root = c.setup().roots[screen].root;
        let (app, cm) = redirected_app(&c, root)?;
        let desktop = X11Desktop::new()?;
        assert_eq!(desktop.uses_shm(), shm);
        let overlay = X11Overlay::new()?;
        let first = watch_hud(&c, &desktop, &overlay).await?;
        overlay.hide_for_capture().await?;
        // A new worker registers its hidden surfaces before its first scene.
        // The previous HUD remains mapped throughout this handover.
        let next = X11Overlay::new()?;
        verify_direct(&c, &desktop, app)?;
        check_windows(&c, std::slice::from_ref(&first), false)?;
        let huds = [first, watch_hud(&c, &desktop, &next).await?];
        assert!(desktop.capture(BOUNDS)?.pixels().all(|p| p.0 == RED));
        verify_mixed(&c, &desktop)?;
        check_windows(&c, &huds, false)?;
        verify_fallback(&c, &desktop, &huds, app, cm)?;
        overlay.restore_after_capture().await?;
        Ok(())
    }

    fn redirected_app(c: &RustConnection, root: Window) -> XResult<(Window, xproto::Atom)> {
        let cm = c.intern_atom(false, b"_NET_WM_CM_S0")?.reply()?.atom;
        c.composite_query_version(0, 4)?.reply()?;
        c.composite_redirect_subwindows(root, Redirect::AUTOMATIC)?
            .check()?;
        let app = c.generate_id()?;
        c.create_window(
            0,
            app,
            root,
            0,
            0,
            640,
            240,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(0x0000ff),
        )?
        .check()?;
        c.map_window(app)?.check()?;
        c.set_selection_owner(app, cm, x11rb::CURRENT_TIME)?
            .check()?;
        Ok((app, cm))
    }

    async fn watch_hud(
        c: &RustConnection,
        desktop: &X11Desktop,
        overlay: &X11Overlay,
    ) -> XResult<HudWindows> {
        let key = ScreenKey::new(desktop.screen, desktop.root);
        let hud = key.huds().windows.pop().unwrap();
        assert!(!hud.visible);
        let scene = Scene {
            revision: 1,
            bounds: BOUNDS,
            shapes: vec![OverlayShape::Box {
                bounds: Rect {
                    x: 40,
                    y: 50,
                    width: 120,
                    height: 85,
                },
            }],
            pill: PillState::Ready,
        };
        let panel = hud
            .panel
            .expect("the Quick Panel must be registered before mapping");
        for window in [hud.canvas, hud.pill, panel] {
            c.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )?
            .check()?;
        }
        overlay
            .present_hud(scene.clone(), Default::default())
            .await?;
        assert_eq!(
            c.get_window_attributes(panel)?.reply()?.map_state,
            MapState::UNMAPPED
        );
        let closed = hud
            .composited
            .then(|| desktop.capture(BOUNDS))
            .transpose()?;
        overlay.toggle_quick_panel();
        overlay.present_hud(scene, Default::default()).await?;
        assert_eq!(
            c.get_window_attributes(panel)?.reply()?.map_state,
            MapState::VIEWABLE
        );
        if let Some(closed) = closed {
            assert!(
                desktop.capture(BOUNDS)? == closed,
                "Quick Panel leaked into capture"
            );
        }
        Ok(hud)
    }

    fn hud_stack(c: &RustConnection, root: Window, huds: &[HudWindows]) -> XResult<Vec<Window>> {
        Ok(c.query_tree(root)?
            .reply()?
            .children
            .into_iter()
            .filter(|w| huds.iter().any(|h| h.surfaces().any(|id| id == *w)))
            .collect())
    }

    fn check_windows(c: &RustConnection, huds: &[HudWindows], hidden: bool) -> XResult<()> {
        let mut expected = Vec::new();
        for window in huds.iter().flat_map(HudWindows::surfaces) {
            assert_eq!(
                c.get_window_attributes(window)?.reply()?.map_state,
                MapState::VIEWABLE
            );
            if hidden {
                expected.push(window);
            }
        }
        let mut seen = Vec::new();
        while let Some(event) = c.poll_for_event()? {
            if let Event::UnmapNotify(e) = event {
                seen.push(e.window);
            }
        }
        expected.sort_unstable();
        seen.sort_unstable();
        assert_eq!(seen, expected, "HUD unmaps");
        Ok(())
    }

    fn verify_direct(c: &RustConnection, desktop: &X11Desktop, app: Window) -> XResult<()> {
        // The HUD is mapped and visibly changes the unfiltered root.
        let raw = x11rb::image::Image::get(c, desktop.root, 0, 0, 640, 240)?.0;
        assert!((18..74).any(|y| (80..560).any(|x| raw.get_pixel(x, y) & 0xffffff != 0xff)));
        let image = desktop.capture(BOUNDS)?;
        assert!(image.pixels().all(|p| p.0 == BLUE));
        c.change_window_attributes(
            app,
            &ChangeWindowAttributesAux::new().background_pixel(0xff0000),
        )?
        .check()?;
        c.clear_area(false, app, 0, 0, 0, 0)?.check()?;
        assert!(desktop.capture(BOUNDS)?.pixels().all(|p| p.0 == RED));
        Ok(())
    }

    fn shaped_popup(c: &RustConnection, root: Window) -> XResult<Window> {
        let popup = c.generate_id()?;
        c.create_window(
            0,
            popup,
            root,
            40,
            20,
            100,
            80,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .background_pixel(0x00ff00)
                .override_redirect(1),
        )?
        .check()?;
        c.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::UNSORTED,
            popup,
            0,
            0,
            &[Rectangle {
                x: 7,
                y: 8,
                width: 31,
                height: 12,
            }],
        )?
        .check()?;
        c.map_window(popup)?.check()?;
        Ok(popup)
    }

    fn translucent_window(c: &RustConnection, s: &xproto::Screen) -> XResult<Window> {
        let root = s.root;
        let alpha = c.generate_id()?;
        let visual = s
            .allowed_depths
            .iter()
            .find(|d| d.depth == 32)
            .unwrap()
            .visuals[0]
            .visual_id;
        let map = c.generate_id()?;
        c.create_colormap(ColormapAlloc::NONE, map, root, visual)?
            .check()?;
        c.create_window(
            32,
            alpha,
            root,
            120,
            20,
            60,
            30,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new()
                .background_pixel(0x80000080)
                .border_pixel(0)
                .colormap(map),
        )?
        .check()?;
        c.map_window(alpha)?.check()?;
        Ok(alpha)
    }

    fn verify_mixed(c: &RustConnection, desktop: &X11Desktop) -> XResult<()> {
        // A shaped popup and an alpha source force clipped server-side composition.
        let popup = shaped_popup(c, desktop.root)?;
        let alpha = translucent_window(c, &c.setup().roots[desktop.screen])?;
        let crop = Rect {
            x: 50,
            y: 25,
            width: 128,
            height: 50,
        };
        for _ in 0..2 {
            for (x, y, p) in desktop.capture(crop)?.enumerate_pixels() {
                let expected = if x < 28 && (3..15).contains(&y) {
                    GREEN
                } else if x >= 70 && y < 25 {
                    [127, 0, 128, 255]
                } else {
                    RED
                };
                assert_eq!(p.0, expected, "at {x},{y}");
            }
        }
        c.destroy_window(alpha)?.check()?;
        c.destroy_window(popup)?.check()?;
        Ok(())
    }

    fn green_tile(c: &RustConnection, s: &xproto::Screen) -> XResult<xproto::Pixmap> {
        let root = s.root;
        let tile = c.generate_id()?;
        c.create_pixmap(s.root_depth, tile, root, 640, 240)?
            .check()?;
        let gc = c.generate_id()?;
        c.create_gc(gc, tile, &CreateGCAux::new().foreground(0x00ff00))?
            .check()?;
        c.poly_fill_rectangle(
            tile,
            gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: 640,
                height: 240,
            }],
        )?
        .check()?;
        Ok(tile)
    }

    fn verify_fallback(
        c: &RustConnection,
        desktop: &X11Desktop,
        huds: &[HudWindows],
        app: Window,
        cm: xproto::Atom,
    ) -> XResult<()> {
        let root = desktop.root;
        // Resizing leaves an unproven gap. The real worker must hide, capture
        // a clean root, and remap every HUD window for this single frame.
        c.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().background_pixel(0x0000ff),
        )?
        .check()?;
        c.configure_window(app, &ConfigureWindowAux::new().width(300))?
            .check()?;
        for hud in huds {
            (hud.hook)(true)?;
        }
        let clean_root = desktop.capture(BOUNDS)?;
        for hud in huds {
            (hud.hook)(false)?;
        }
        for (x, y, p) in clean_root.enumerate_pixels() {
            assert_eq!(p.0, if x < 300 { RED } else { BLUE }, "at {x},{y}");
        }
        check_windows(c, huds, true)?;
        let split = || -> XResult<()> {
            let before = hud_stack(c, root, huds)?;
            assert_eq!(before.len(), 3 * huds.len());
            assert_eq!(desktop.capture(BOUNDS)?, clean_root);
            let after = hud_stack(c, root, huds)?;
            assert_eq!(
                before.last(),
                after.last(),
                "fallback changed topmost HUD window"
            );
            assert_eq!(before, after);
            check_windows(c, huds, true)
        };
        split()?;
        // The earlier worker can have the topmost Pill, with interleaved
        // Canvases. Restoration must follow server order, not creation order.
        c.configure_window(
            huds[0].pill,
            &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
        )?
        .check()?;
        split()?;

        // An advertised pixmap can be unrelated to what is actually visible.
        let wallpaper = c.intern_atom(false, b"_XROOTPMAP_ID")?.reply()?.atom;
        let advertise = |id| -> XResult<()> {
            c.change_property32(PropMode::REPLACE, root, wallpaper, AtomEnum::PIXMAP, &[id])?
                .check()?;
            Ok(())
        };
        advertise(root)?;
        split()?;

        let tile = green_tile(c, &c.setup().roots[desktop.screen])?;
        advertise(tile)?;
        split()?;

        c.set_selection_owner(x11rb::NONE, cm, x11rb::CURRENT_TIME)?
            .check()?;
        split()?;
        assert!(desktop.capture(Rect { x: -1, ..BOUNDS }).is_err());
        check_windows(c, huds, true)?;

        // Full coverage alone is insufficient when the manager has stopped
        // redirecting fullscreen clients. A bare desktop needs the same path.
        c.set_selection_owner(app, cm, x11rb::CURRENT_TIME)?
            .check()?;
        c.configure_window(app, &ConfigureWindowAux::new().width(640))?
            .check()?;
        c.composite_unredirect_subwindows(root, Redirect::AUTOMATIC)?
            .check()?;
        assert!(desktop.capture(BOUNDS)?.pixels().all(|p| p.0 == RED));
        check_windows(c, huds, true)?;
        c.unmap_window(app)?.check()?;
        assert!(desktop.capture(BOUNDS)?.pixels().all(|p| p.0 == BLUE));
        check_windows(c, huds, true)?;
        Ok(())
    }

    #[tokio::test]
    async fn isolated_xvfb_window_list_and_errors() -> XResult<()> {
        if std::env::var_os(CHILD).is_none() {
            return run_xvfb("isolated_xvfb_window_list_and_errors", "windows", "");
        }
        let (c, _) = x11rb::connect(None)?;
        let desktop = X11Desktop::new()?;

        // Without an EWMH _NET_CLIENT_LIST property, enumeration must fail
        // explicitly at the driver boundary instead of degrading to Ok(None).
        let err = DesktopBackend::list_windows(&desktop).await.unwrap_err();
        assert!(
            matches!(err, DesktopError::Unavailable(ref msg) if msg.contains("_NET_CLIENT_LIST")),
            "expected missing _NET_CLIENT_LIST error, got: {err:?}"
        );

        let net_client_list = c.intern_atom(false, b"_NET_CLIENT_LIST")?.reply()?.atom;
        c.change_property8(
            PropMode::REPLACE,
            desktop.root,
            net_client_list,
            AtomEnum::STRING,
            b"invalid-client-list",
        )?
        .check()?;
        let err = DesktopBackend::list_windows(&desktop).await.unwrap_err();
        assert!(
            matches!(err, DesktopError::Unavailable(ref msg) if msg.contains("_NET_CLIENT_LIST")),
            "expected malformed _NET_CLIENT_LIST error, got: {err:?}"
        );

        // An empty WINDOW-typed _NET_CLIENT_LIST is a valid empty desktop.
        c.change_property32(
            PropMode::REPLACE,
            desktop.root,
            net_client_list,
            AtomEnum::WINDOW,
            &[],
        )?
        .check()?;
        assert_eq!(
            DesktopBackend::list_windows(&desktop).await?,
            Some(Vec::new())
        );

        let net_wm_name = c.intern_atom(false, b"_NET_WM_NAME")?.reply()?.atom;
        let utf8_string = c.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
        let pill_atom = c.intern_atom(false, PILL_ATOM)?.reply()?.atom;

        let make_client = |net_title: Option<&[u8]>,
                           legacy_title: Option<&[u8]>,
                           wm_class: Option<&[u8]>|
         -> XResult<Window> {
            let win = c.generate_id()?;
            c.create_window(
                0,
                win,
                desktop.root,
                0,
                0,
                100,
                80,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )?
            .check()?;
            if let Some(title) = net_title {
                c.change_property8(PropMode::REPLACE, win, net_wm_name, utf8_string, title)?
                    .check()?;
            }
            if let Some(title) = legacy_title {
                c.change_property8(
                    PropMode::REPLACE,
                    win,
                    AtomEnum::WM_NAME,
                    AtomEnum::STRING,
                    title,
                )?
                .check()?;
            }
            if let Some(class) = wm_class {
                c.change_property8(
                    PropMode::REPLACE,
                    win,
                    AtomEnum::WM_CLASS,
                    AtomEnum::STRING,
                    class,
                )?
                .check()?;
            }
            Ok(win)
        };

        let browser_nautilus = make_client(
            Some(b"Notes - org.gnome.Nautilus"),
            None,
            Some(b"Navigator\0firefox\0"),
        )?;
        let nautilus = make_client(
            Some(b"Home"),
            None,
            Some(b"org.gnome.Nautilus\0org.gnome.Nautilus\0"),
        )?;
        let browser_vbox = make_client(
            Some(b"Notes - VirtualBox Machine"),
            None,
            Some(b"Navigator\0firefox\0"),
        )?;
        let vbox = make_client(
            None,
            Some(b"Ubuntu   24.04\t[Running]"),
            Some(b"VirtualBox Machine\0VirtualBox Machine\0"),
        )?;
        let pill = make_client(Some(b"DeskDive Pill"), None, Some(b"deskdive\0DeskDive\0"))?;
        c.change_property32(PropMode::REPLACE, pill, pill_atom, AtomEnum::CARDINAL, &[1])?
            .check()?;
        let malformed_net_name = make_client(
            None,
            Some(b"Fallback Title"),
            Some(b"fallback\0FallbackApp\0"),
        )?;
        c.change_property32(
            PropMode::REPLACE,
            malformed_net_name,
            net_wm_name,
            AtomEnum::CARDINAL,
            &[0],
        )?
        .check()?;
        let untitled = make_client(None, Some(b"   "), Some(b"empty\0Empty\0"))?;
        let disappeared = make_client(Some(b"Gone"), None, Some(b"gone\0Gone\0"))?;
        c.destroy_window(disappeared)?.check()?;

        c.change_property32(
            PropMode::REPLACE,
            desktop.root,
            net_client_list,
            AtomEnum::WINDOW,
            &[
                browser_nautilus,
                nautilus,
                browser_vbox,
                vbox,
                malformed_net_name,
                pill,
                untitled,
                disappeared,
            ],
        )?
        .check()?;

        let candidates = DesktopBackend::list_windows(&desktop)
            .await?
            .expect("X11 desktop supports window enumeration");
        assert_eq!(
            candidates,
            vec![
                FocusCandidate {
                    id: browser_nautilus.to_string(),
                    title: "Notes - org.gnome.Nautilus".into(),
                    app: Some("Navigator".into()),
                    class: Some("firefox".into()),
                },
                FocusCandidate {
                    id: nautilus.to_string(),
                    title: "Home".into(),
                    app: Some("org.gnome.Nautilus".into()),
                    class: Some("org.gnome.Nautilus".into()),
                },
                FocusCandidate {
                    id: browser_vbox.to_string(),
                    title: "Notes - VirtualBox Machine".into(),
                    app: Some("Navigator".into()),
                    class: Some("firefox".into()),
                },
                FocusCandidate {
                    id: vbox.to_string(),
                    title: "Ubuntu   24.04\t[Running]".into(),
                    app: Some("VirtualBox Machine".into()),
                    class: Some("VirtualBox Machine".into()),
                },
                FocusCandidate {
                    id: malformed_net_name.to_string(),
                    title: "Fallback Title".into(),
                    app: Some("fallback".into()),
                    class: Some("FallbackApp".into()),
                },
            ]
        );
        assert_eq!(
            crate::desktop::focus::pick_focus_window(&candidates, "org.gnome.Nautilus"),
            FocusMatch::Unique(&candidates[1])
        );
        assert_eq!(
            crate::desktop::focus::pick_focus_window(&candidates, "VirtualBox Machine"),
            FocusMatch::Unique(&candidates[3])
        );

        // When keyboard focus lands on a named child widget inside a managed
        // top-level client, active_window() must still report the managed
        // _NET_CLIENT_LIST XID so post-activation ID verification matches.
        let focus_child = c.generate_id()?;
        c.create_window(
            0,
            focus_child,
            nautilus,
            10,
            10,
            40,
            20,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        c.change_property8(
            PropMode::REPLACE,
            focus_child,
            net_wm_name,
            utf8_string,
            b"Child Text Entry",
        )?
        .check()?;
        c.change_property8(
            PropMode::REPLACE,
            focus_child,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"child\0ChildWidget\0",
        )?
        .check()?;
        c.map_window(nautilus)?.check()?;
        c.map_window(focus_child)?.check()?;
        c.set_input_focus(xproto::InputFocus::PARENT, focus_child, x11rb::CURRENT_TIME)?
            .check()?;
        assert_eq!(c.get_input_focus()?.reply()?.focus, focus_child);

        let (active, _) = desktop
            .active_window(&[])?
            .expect("focused child must resolve to active managed window");
        assert_eq!(active.id, nautilus.to_string());
        assert_eq!(active.title, "Home");
        assert_eq!(active.app.as_deref(), Some("org.gnome.Nautilus"));
        Ok(())
    }
}
