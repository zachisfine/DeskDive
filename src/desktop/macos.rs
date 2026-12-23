//! Quartz desktop. Screen capture, input monitoring and posting have separate
//! macOS permissions. Construction never opens a permission prompt.
use super::*;
use core_graphics::{
    access::ScreenCaptureAccess,
    display::{CGPoint, CGRect},
    event::{
        CGEvent, CGEventFlags as Flags, CGEventTapLocation as Tap, CGEventType as Event,
        CGMouseButton as Button, EventField as Field, KeyCode, ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID as Source},
    sys::{CGEventRef, CGEventSourceRef},
};
use std::sync::{Mutex, OnceLock, RwLock};

pub(super) mod accessibility;
mod filter;
mod monitor;
pub(crate) mod objc;
pub(crate) mod protected;
mod screen;
pub(crate) use filter::valid_hud;
pub(crate) use screen::Screen;
pub(crate) use screen::{capture_capabilities, screens};

#[derive(Clone, Copy)]
pub(crate) struct Hud {
    pub(crate) ids: [u32; 3],
    pub(crate) ids_complete: bool,
    pub(crate) pill: Option<CGRect>,
    pub(crate) pill_surface: Option<CGRect>,
    pub(crate) pill_ignoring: bool,
    pub(crate) trusted_pill: bool,
    pub(crate) panel: Option<CGRect>,
}

#[derive(Default)]
pub(crate) struct HudState {
    pub(crate) visible: Option<Hud>,
    generation: u64,
    // Keep the IDs published at the start of this generation as windows hide.
    shown_ids: [u32; 3],
    show_pending: bool,
}

impl HudState {
    pub(crate) fn begin_show(&mut self) {
        self.show_pending = true;
        self.generation = self.generation.wrapping_add(1);
    }

    pub(crate) fn publish(&mut self, visible: Option<Hud>) {
        let previous = self.visible.as_ref().map_or([0; 3], |hud| hud.ids);
        let next = visible.as_ref().map_or([0; 3], |hud| hud.ids);
        if self.show_pending
            || visible.as_ref().is_some_and(|hud| !hud.ids_complete)
            || !filter::covers_ids(previous, next)
        {
            if !self.show_pending {
                self.generation = self.generation.wrapping_add(1);
            }
            self.shown_ids = next;
        }
        self.visible = visible;
        self.show_pending = false;
    }

    fn post_capture_covered(&self, before: ([u32; 3], u64)) -> bool {
        self.snapshot().is_some_and(|(ids, generation)| {
            generation == before.1 && filter::covers_ids(before.0, ids)
        })
    }

    fn window_retired(&self, generation: u64, id: u32) -> bool {
        id != 0
            && self.shown_ids.contains(&id)
            && self
                .snapshot()
                .is_some_and(|(visible, current)| current == generation && !visible.contains(&id))
    }

    fn snapshot(&self) -> Option<([u32; 3], u64)> {
        let visible = self.visible.as_ref();
        if self.show_pending || visible.is_some_and(|hud| !hud.ids_complete) {
            return None;
        }
        Some((visible.map_or([0; 3], |hud| hud.ids), self.generation))
    }
}

pub(crate) static HUD: Mutex<HudState> = Mutex::new(HudState {
    visible: None,
    generation: 0,
    shown_ids: [0; 3],
    show_pending: false,
});

unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGEventSourceButtonState(source: Source, button: Button) -> bool;
    // CGEvent::new_scroll_event is behind core-graphics' optional highsierra feature.
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        count: u32,
        y: i32,
        x: i32,
        z: i32,
    ) -> CGEventRef;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventSetLocation(event: CGEventRef, location: CGPoint);
    fn CGEventPost(tap: Tap, event: CGEventRef);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stroke {
    code: u16,
    modifier: Flags,
}

#[derive(Default)]
struct Input {
    keys: PressedKeys<Stroke>,
    held: Vec<MouseButton>,
    clicks: u8,
}

impl Input {
    fn prepare_key(&mut self, key: &str, pressed: bool) -> Result<Option<Stroke>, DesktopError> {
        if pressed {
            let code = keycode(key)?;
            if self.keys.strokes().any(|s| s.code == code) {
                return Err(DesktopError::InvalidInput("duplicate Quartz key".into()));
            }
            Ok(Some(Stroke {
                code,
                modifier: modifier(code),
            }))
        } else {
            // One Quartz stroke per logical key. Preview the retained up without
            // acknowledging it so CGEvent creation can fail outside this lock.
            Ok(self.keys.release(key, Err).err())
        }
    }

    fn send_key(
        &mut self,
        key: &str,
        stroke: Stroke,
        pressed: bool,
        mut send: impl FnMut(Flags) -> Result<(), DesktopError>,
    ) -> Result<(), DesktopError> {
        let mut flags = self
            .keys
            .strokes()
            .fold(Flags::empty(), |f, s| f | s.modifier);
        flags.set(stroke.modifier, pressed);
        if pressed {
            self.keys.press(key, [stroke], |_, _| send(flags))
        } else {
            self.keys.release(key, |_| send(flags))
        }
    }
}

#[derive(Clone)]
pub struct MacDesktop {
    core: Arc<DesktopCore>,
    screens: Arc<RwLock<Vec<Screen>>>,
    input: Arc<Mutex<Input>>,
    // Driver::active_window has no policy parameter. The pre-capture probe
    // binds the same immutable policy for metadata on every display.
    exclusions: Arc<OnceLock<Vec<String>>>,
    capabilities: Capabilities,
}

impl MacDesktop {
    fn initial_capabilities() -> Capabilities {
        let (capture, capture_exclusion) = capture_capabilities();
        let monitoring = unsafe { CGPreflightListenEventAccess() };
        Capabilities {
            capture,
            capture_exclusion,
            input_injection: unsafe { CGPreflightPostEventAccess() },
            physical_input_monitoring: monitoring,
            // A listen-only event tap cannot consume Ctrl+Enter or prove its origin.
            keyboard_confirmation: false,
            intervention: monitoring.then_some(crate::desktop::InterventionCapability {
                source: crate::desktop::InterventionSource::QuartzEventTap,
                relinquishment_bound: std::time::Duration::from_millis(100),
            }),
        }
    }

    pub fn new() -> Result<Self, DesktopError> {
        Ok(Self {
            capabilities: Self::initial_capabilities(),
            core: Arc::default(),
            screens: Arc::new(RwLock::new(screens()?)),
            input: Arc::default(),
            exclusions: Arc::default(),
        })
    }

    fn exclusions(&self) -> &[String] {
        self.exclusions.get().map(Vec::as_slice).unwrap_or_default()
    }
}

pub(crate) fn marker() -> i64 {
    0x4453_4b44_0000_0000 | i64::from(std::process::id())
}

fn event_error(_: ()) -> DesktopError {
    DesktopError::Backend("CGEventCreate".into())
}

fn require_permission(granted: bool, setting: &str) -> Result<(), DesktopError> {
    if !granted {
        return Err(DesktopError::Unavailable(format!(
            "Enable {setting} for the app running DeskDive in System Settings > Privacy & Security, then reopen the app"
        )));
    }
    Ok(())
}

fn check_access() -> Result<(), DesktopError> {
    require_permission(unsafe { CGPreflightPostEventAccess() }, "Accessibility")
}

use protected::ProtectedEntryReason::QueryFailed;
use protected::{Foreground, ProtectedEntryReason};
use std::ffi::{CStr, c_char, c_void};
type CFRef = *const c_void;
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> CFRef;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementGetPid(element: CFRef, pid: *mut i32) -> i32;
    fn AXUIElementCopyAttributeValue(element: CFRef, key: CFRef, value: *mut CFRef) -> i32;
    fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(value: CFRef, kind: u32, out: *mut c_void) -> u8;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: CFRef);
    fn CFEqual(a: CFRef, b: CFRef) -> u8;
    fn CFDictionaryGetValue(dict: CFRef, key: CFRef) -> objc::Id;
    fn CFGetTypeID(value: CFRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithCString(allocator: CFRef, bytes: *const c_char, encoding: u32) -> CFRef;
    fn CFStringGetCString(value: CFRef, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
}

struct OwnedCF(CFRef);
impl PartialEq for OwnedCF {
    fn eq(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.0, other.0) != 0 }
    }
}

impl Drop for OwnedCF {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}
const UTF8: u32 = 0x08000100;
impl OwnedCF {
    fn system() -> Result<Self, ProtectedEntryReason> {
        let system = unsafe { AXUIElementCreateSystemWide() };
        if system.is_null() {
            return Err(QueryFailed);
        }
        Self(system).element()
    }

    fn element(self) -> Result<Self, ProtectedEntryReason> {
        unsafe {
            if CFGetTypeID(self.0) != AXUIElementGetTypeID()
                || AXUIElementSetMessagingTimeout(self.0, 0.15) != 0
            {
                return Err(QueryFailed);
            }
        }
        Ok(self)
    }

    fn pid(&self) -> Result<i32, ProtectedEntryReason> {
        let mut pid = 0;
        if unsafe { AXUIElementGetPid(self.0, &mut pid) } != 0 || pid <= 0 {
            return Err(QueryFailed);
        }
        Ok(pid)
    }

    fn required_element(&self, name: &CStr) -> Result<Self, ProtectedEntryReason> {
        self.attribute(name)?.ok_or(QueryFailed)?.element()
    }

    fn attribute(&self, name: &CStr) -> Result<Option<Self>, ProtectedEntryReason> {
        let (status, value) = self.copy_attribute(name)?;
        protected::ax_attribute(status, value)
    }

    fn copy_attribute(&self, name: &CStr) -> Result<(i32, Option<Self>), ProtectedEntryReason> {
        unsafe {
            let key = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
            if key.is_null() {
                return Err(QueryFailed);
            }
            let key = OwnedCF(key);
            let mut value = std::ptr::null();
            let status = AXUIElementCopyAttributeValue(self.0, key.0, &mut value);
            Ok((status, (!value.is_null()).then(|| Self(value))))
        }
    }

    fn string(&self, name: &CStr) -> Result<Option<String>, ProtectedEntryReason> {
        let Some(value) = self.attribute(name)? else {
            return Ok(None);
        };
        let mut buf = [0; 256];
        unsafe {
            if CFGetTypeID(value.0) != CFStringGetTypeID()
                || CFStringGetCString(value.0, buf.as_mut_ptr(), buf.len() as isize, UTF8) == 0
            {
                return Err(QueryFailed);
            }
            let text = CStr::from_ptr(buf.as_ptr())
                .to_str()
                .map_err(|_| QueryFailed)?;
            Ok(Some(text.to_owned()))
        }
    }

    fn focused_control(
        &self,
        foreground: &Foreground<Self>,
    ) -> Result<Option<Self>, ProtectedEntryReason> {
        let Some(control) = self.attribute(c"AXFocusedUIElement")? else {
            return Ok(None);
        };
        let control = control.element()?;
        let role = control.string(c"AXRole")?;
        let subrole = control.string(c"AXSubrole");
        protected::check_roles(
            role.as_deref(),
            subrole.as_ref().map(|s| s.as_deref()).map_err(|e| *e),
        )?;
        if control.pid()? != foreground.pid
            || control.required_element(c"AXWindow")? != foreground.window
        {
            return Err(QueryFailed);
        }
        Ok(Some(control))
    }

    fn foreground(&self) -> Result<(Self, Foreground<Self>), ProtectedEntryReason> {
        let (status, value) = self.copy_attribute(c"AXFocusedApplication")?;
        let app = protected::ax_focused_application(status, value)?.element()?;
        let pid = app.pid()?;
        let window = app.required_element(c"AXFocusedWindow")?;
        if window.pid()? != pid {
            return Err(QueryFailed);
        }
        let (application, window_id) = window.quartz_identity(pid)?;
        Ok((
            app,
            Foreground {
                pid,
                application,
                window_id,
                window,
            },
        ))
    }

    fn frame(&self, can_continue: impl FnOnce() -> bool) -> Result<CGRect, ProtectedEntryReason> {
        let position = self.attribute(c"AXPosition")?.ok_or(QueryFailed)?;
        if !can_continue() {
            return Err(QueryFailed);
        }
        let size = self.attribute(c"AXSize")?.ok_or(QueryFailed)?;
        let mut frame = CGRect::default();
        unsafe {
            const AX_POINT: u32 = 1;
            const AX_SIZE: u32 = 2;
            if CFGetTypeID(position.0) != AXValueGetTypeID()
                || CFGetTypeID(size.0) != AXValueGetTypeID()
                || AXValueGetValue(position.0, AX_POINT, (&raw mut frame.origin).cast()) == 0
                || AXValueGetValue(size.0, AX_SIZE, (&raw mut frame.size).cast()) == 0
                || frame.is_empty()
            {
                return Err(QueryFailed);
            }
        }
        Ok(frame)
    }

    // Match the same frontmost layer-zero window as screen::active_window.
    // AX and Quartz both report global points, including on mixed-DPI desktops.
    fn quartz_identity(&self, pid: i32) -> Result<(String, u32), ProtectedEntryReason> {
        use core_graphics::window;
        use objc::{Pool, msg};
        unsafe extern "C" {
            fn CGRectMakeWithDictionaryRepresentation(value: CFRef, rect: *mut CGRect) -> bool;
            fn CGRectEqualToRect(a: CGRect, b: CGRect) -> bool;
        }
        let frame = self.frame(|| true)?;
        let _pool = Pool::new();
        unsafe {
            let list = window::copy_window_info(
                window::kCGWindowListOptionOnScreenOnly
                    | window::kCGWindowListExcludeDesktopElements,
                0,
            )
            .ok_or(QueryFailed)?;
            for dict in &list {
                let value = |key| CFDictionaryGetValue(*dict, key);
                if msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32) != pid
                    || msg!(value(window::kCGWindowLayer.cast()), c"intValue", i32) != 0
                {
                    continue;
                }
                let bounds = value(window::kCGWindowBounds.cast());
                let mut rect = CGRect::default();
                if bounds.is_null()
                    || !CGRectMakeWithDictionaryRepresentation(bounds, &mut rect)
                    || !CGRectEqualToRect(frame, rect)
                {
                    return Err(QueryFailed);
                }
                let id = msg!(
                    value(window::kCGWindowNumber.cast()),
                    c"unsignedIntValue",
                    u32
                );
                let name = msg!(
                    value(window::kCGWindowOwnerName.cast()),
                    c"UTF8String",
                    *const c_char
                );
                if name.is_null() || id == 0 {
                    return Err(QueryFailed);
                }
                return Ok((
                    CStr::from_ptr(name)
                        .to_str()
                        .map_err(|_| QueryFailed)?
                        .to_owned(),
                    id,
                ));
            }
        }
        Err(QueryFailed)
    }
}

fn source(preflight: bool) -> Result<CGEventSource, DesktopError> {
    // Always attempt the matching up event, even if access changed after down.
    if preflight {
        check_access()?;
    }
    CGEventSource::new(Source::Private).map_err(event_error)
}

fn post(event: &CGEvent) {
    event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, marker());
    event.post(Tap::HID);
}

pub(crate) fn hud_pointer() -> Result<Option<(i32, i32)>, DesktopError> {
    let p = cursor()?;
    Ok(screens()?
        .into_iter()
        .find(|s| s.points.contains(&p))
        .map(|s| s.to_pixels(p)))
}

pub(crate) fn current_pointer() -> Option<CGPoint> {
    cursor().ok()
}

fn cursor() -> Result<CGPoint, DesktopError> {
    let source = CGEventSource::new(Source::CombinedSessionState).map_err(event_error)?;
    Ok(CGEvent::new(source).map_err(event_error)?.location())
}

fn button_events(button: MouseButton) -> (Button, Event, Event, Event) {
    use Event::*;
    match button {
        MouseButton::Left => (Button::Left, LeftMouseDown, LeftMouseUp, LeftMouseDragged),
        MouseButton::Right => (
            Button::Right,
            RightMouseDown,
            RightMouseUp,
            RightMouseDragged,
        ),
        MouseButton::Middle => (
            Button::Center,
            OtherMouseDown,
            OtherMouseUp,
            OtherMouseDragged,
        ),
    }
}

fn modifier(code: u16) -> Flags {
    match code {
        KeyCode::COMMAND | KeyCode::RIGHT_COMMAND => Flags::CGEventFlagCommand,
        KeyCode::SHIFT | KeyCode::RIGHT_SHIFT => Flags::CGEventFlagShift,
        KeyCode::OPTION | KeyCode::RIGHT_OPTION => Flags::CGEventFlagAlternate,
        KeyCode::CONTROL | KeyCode::RIGHT_CONTROL => Flags::CGEventFlagControl,
        KeyCode::FUNCTION => Flags::CGEventFlagSecondaryFn,
        KeyCode::CAPS_LOCK => Flags::CGEventFlagAlphaShift,
        _ => Flags::empty(),
    }
}

fn keycode(key: &str) -> Result<u16, DesktopError> {
    use KeyCode as K;
    let name = key.to_ascii_lowercase();
    // ANSI positions from Carbon Events.h. Text uses Unicode events below.
    const ANSI: &str = "asdfhgzxcv\0bqweryt123465=97-80]ou[ip\0lj'k;\\,/nm.";
    if name.len() == 1
        && key != "\0"
        && let Some(code) = ANSI.find(&name)
    {
        return Ok(code as u16);
    }
    Ok(match name.as_str() {
        key if protected::is_command(key) => K::COMMAND,
        "shift" => K::SHIFT,
        "option" | "alt" => K::OPTION,
        "ctrl" | "control" => K::CONTROL,
        "fn" => K::FUNCTION,
        "return" | "enter" => K::RETURN,
        "space" | " " => K::SPACE,
        "tab" => K::TAB,
        "backspace" => K::DELETE,
        "delete" | "del" => K::FORWARD_DELETE,
        "esc" | "escape" => K::ESCAPE,
        "home" => K::HOME,
        "end" => K::END,
        "pageup" | "page_up" => K::PAGE_UP,
        "pagedown" | "page_down" => K::PAGE_DOWN,
        "up" | "arrowup" => K::UP_ARROW,
        "down" | "arrowdown" => K::DOWN_ARROW,
        "left" | "arrowleft" => K::LEFT_ARROW,
        "right" | "arrowright" => K::RIGHT_ARROW,
        "\x60" => K::ANSI_GRAVE,
        _ => name
            .strip_prefix('f')
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| {
                [
                    K::F1,
                    K::F2,
                    K::F3,
                    K::F4,
                    K::F5,
                    K::F6,
                    K::F7,
                    K::F8,
                    K::F9,
                    K::F10,
                    K::F11,
                    K::F12,
                ]
                .get(i)
                .copied()
            })
            .ok_or_else(|| DesktopError::InvalidInput(format!("key {key}")))?,
    })
}

impl MacDesktop {
    fn pointer_location(&self, x: i32, y: i32) -> Result<CGPoint, DesktopError> {
        self.screens
            .read()
            .unwrap()
            .iter()
            .find(|s| s.pixels.contains(x, y))
            .map(|s| s.to_point(x, y))
            .ok_or_else(|| DesktopError::InvalidInput(format!("display gap ({x}, {y})")))
    }

    fn post_button(
        &self,
        button: MouseButton,
        pressed: bool,
        location: CGPoint,
    ) -> Result<(), DesktopError> {
        let (b, down, up, _) = button_events(button);
        let event = CGEvent::new_mouse_event(
            source(pressed)?,
            if pressed { down } else { up },
            location,
            b,
        )
        .map_err(event_error)?;
        let mut state = self.input.lock().unwrap();
        event.set_integer_value_field(Field::MOUSE_EVENT_CLICK_STATE, state.clicks.max(1).into());
        post(&event);
        state.held.retain(|&held| held != button);
        if pressed {
            state.held.push(button);
        }
        Ok(())
    }
}

impl Driver for MacDesktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn supports_bounded_hold(&self) -> bool {
        true
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        let current = screens()?;
        let monitors: Vec<MonitorInfo> = current.iter().map(Screen::info).collect();
        *self.screens.write().unwrap() = current;
        Ok(monitors)
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        let current = self.screens.read().unwrap().clone();
        screen::capture(&current, bounds)
    }

    fn probe_app_exclusion(&self, source: Rect, apps: &[String]) -> AppCoverage {
        if apps.is_empty() {
            return AppCoverage::Covered;
        }
        if self.exclusions.get_or_init(|| apps.to_vec()) != apps {
            return AppCoverage::Uncertain;
        }
        screen::app_coverage(source, apps)
    }

    fn active_window(
        &self,
        apps: &[String],
    ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
        let current = self.screens.read().unwrap().clone();
        Ok(screen::active_window(&current, apps))
    }

    fn hit_test(&self, (x, y): (i32, i32), _: &WindowIdentity) -> Option<WindowIdentity> {
        let screens = self.screens.read().ok()?.clone();
        let display = screens.iter().find(|s| s.pixels.contains(x, y))?;
        screen::front_window(
            &screens,
            self.exclusions(),
            Some(display.to_point(x, y)),
            false,
        )
        .map(|(_, identity)| identity)
    }

    fn preflight_target<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        let driver = self.clone();
        let target = target.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || screen::preflight(&driver, &target))
                .await
                .unwrap_or(CheckResult::Unavailable)
        })
    }

    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let p = cursor()?;
        Ok(self
            .screens
            .read()
            .unwrap()
            .iter()
            .find(|s| s.points.contains(&p))
            .map(|s| {
                let (x, y) = s.to_pixels(p);
                let down = |b| unsafe { CGEventSourceButtonState(Source::CombinedSessionState, b) };
                (x, y, down(Button::Left), down(Button::Right))
            }))
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let p = self.pointer_location(x, y)?;
        let device = source(true)?;
        let held = self.input.lock().unwrap().held.last().copied();
        let (button, kind) = match held {
            Some(button) => {
                let (b, _, _, drag) = button_events(button);
                (b, drag)
            }
            None => (Button::Left, Event::MouseMoved),
        };
        let event = CGEvent::new_mouse_event(device, kind, p, button).map_err(event_error)?;
        let state = self.input.lock().unwrap();
        if state.held.last().copied() != held {
            return Err(DesktopError::Cancelled);
        }
        post(&event);
        Ok(())
    }

    fn click_count(&self, count: u8) {
        self.input.lock().unwrap().clicks = count;
    }

    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        self.post_button(button, pressed, cursor()?)
    }

    fn button_needs_release(&self, button: MouseButton) -> bool {
        self.input.lock().unwrap().held.contains(&button)
    }
    fn button_at(
        &self,
        button: MouseButton,
        pressed: bool,
        (x, y): (i32, i32),
    ) -> Result<(), DesktopError> {
        // Quartz can report the previous cursor position while a posted move
        // is still in flight. Drag edges already have resolved locations.
        self.post_button(button, pressed, self.pointer_location(x, y)?)
    }

    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        let p = cursor()?;
        check_access()?;
        // The create-rule event is released after posting, just as CGEvent::drop does.
        unsafe {
            let wheel = CGEventCreateScrollWheelEvent2(
                std::ptr::null_mut(),
                ScrollEventUnit::LINE,
                1,
                delta,
                0,
                0,
            );
            if wheel.is_null() {
                return Err(event_error(()));
            }
            CGEventSetLocation(wheel, p);
            CGEventSetIntegerValueField(wheel, Field::EVENT_SOURCE_USER_DATA, marker());
            CGEventPost(Tap::HID, wheel);
            CFRelease(wheel.cast());
        }
        Ok(())
    }

    fn paste_chord(&self) -> Vec<String> {
        vec!["Meta".into(), "v".into()]
    }

    async fn text_entry_evidence(&self) -> Result<TextEntryEvidence, DesktopError> {
        Ok(semantic::ax::text_entry(self.exclusions()).await)
    }

    async fn before_key_down(
        &self,
        key: &str,
        held: &[String],
        token: &CancellationToken,
        interrupted: &CancellationToken,
    ) -> Result<(), DesktopError> {
        protected::guard_key_down(
            key,
            held,
            token,
            interrupted,
            Driver::text_entry_evidence(self),
        )
        .await
    }

    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        let Some(stroke) = self.input.lock().unwrap().prepare_key(key, pressed)? else {
            return Ok(());
        };
        let event = CGEvent::new_keyboard_event(source(pressed)?, stroke.code, pressed)
            .map_err(event_error)?;
        if !stroke.modifier.is_empty() {
            event.set_type(Event::FlagsChanged);
        }
        self.input
            .lock()
            .unwrap()
            .send_key(key, stroke, pressed, |flags| {
                event.set_flags(flags);
                post(&event);
                Ok(())
            })
    }

    fn key_needs_release(&self, key: &str) -> bool {
        self.input.lock().unwrap().keys.held(key)
    }

    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        protected::type_text(
            text,
            || Driver::text_entry_evidence(self),
            |ch| {
                // Only the probe may outlive cancellation. Post both edges together
                // on the applying task after it regains control.
                let source = source(true)?;
                let down =
                    CGEvent::new_keyboard_event(source.clone(), 0, true).map_err(event_error)?;
                let up = CGEvent::new_keyboard_event(source, 0, false).map_err(event_error)?;
                let mut buf = [0; 2];
                let text = ch.encode_utf16(&mut buf);
                for event in [down, up] {
                    event.set_string_from_utf16_unchecked(text);
                    post(&event);
                }
                Ok(())
            },
        )
        .await
    }

    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        monitor::events(self.screens.clone())
    }

    fn caps(&self) -> Capabilities {
        self.capabilities
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_uses_the_down_code_and_retries_only_failed_edges() {
        let mut input = Input::default();
        let shift = input.prepare_key("shift", true).unwrap().unwrap();
        let shifted = Flags::CGEventFlagShift;
        input
            .send_key("shift", shift, true, |flags| {
                assert_eq!(flags, shifted);
                Ok(())
            })
            .unwrap();
        assert!(input.prepare_key("Shift", true).is_err());
        // An unresolvable logical name simulates a mapping disappearing.
        let key = Stroke {
            code: KeyCode::ANSI_C,
            modifier: Flags::empty(),
        };
        input
            .send_key("old layout", key, true, |flags| {
                assert_eq!(flags, shifted);
                Ok(())
            })
            .unwrap();
        assert_eq!(input.prepare_key("old layout", false).unwrap(), Some(key));
        assert!(
            input
                .send_key("old layout", key, false, |_| Err(event_error(())))
                .is_err()
        );
        assert!(input.keys.held("old layout"));
        input
            .send_key("shift", shift, false, |flags| {
                assert!(flags.is_empty());
                Ok(())
            })
            .unwrap();
        assert_eq!(input.prepare_key("shift", false).unwrap(), None);
        assert_eq!(input.prepare_key("old layout", false).unwrap(), Some(key));
        input
            .send_key("old layout", key, false, |flags| {
                assert!(flags.is_empty());
                Ok(())
            })
            .unwrap();
        assert_eq!(input.keys.strokes().count(), 0);
    }

    #[test]
    fn failed_down_does_not_commit_a_modifier_transition() {
        let mut input = Input::default();
        let cmd = input.prepare_key("cmd", true).unwrap().unwrap();
        assert!(
            input
                .send_key("cmd", cmd, true, |_| Err(event_error(())))
                .is_err()
        );
        assert!(!input.keys.held("cmd"));
        let shift = input.prepare_key("shift", true).unwrap().unwrap();
        input
            .send_key("shift", shift, true, |flags| {
                assert_eq!(flags, Flags::CGEventFlagShift);
                Ok(())
            })
            .unwrap();
        assert!(input.prepare_key("unknown", true).is_err());
        assert!(input.keys.held("shift"));
        input
            .send_key("shift", shift, false, |flags| {
                assert!(flags.is_empty());
                Ok(())
            })
            .unwrap();
        assert!(!input.keys.held("shift"));
    }

    #[test]
    fn denied_permissions_name_the_setting_and_can_be_rechecked() {
        for setting in ["Accessibility", "Input Monitoring", "Screen Recording"] {
            assert!(matches!(
                require_permission(false, setting),
                Err(DesktopError::Unavailable(message)) if message.contains(setting)
            ));
            require_permission(true, setting).unwrap();
        }
    }

    #[test]
    fn hud_snapshot_detects_transient_visibility_and_requires_both_ids() {
        let mut state = HudState::default();
        assert_eq!(state.snapshot(), Some(([0; 3], 0)));
        state.begin_show();
        assert_eq!(state.snapshot(), None);
        state.publish(Some(Hud {
            ids: [1, 0, 0],
            ids_complete: false,
            panel: None,
            pill: Some(CGRect::default()),
            pill_surface: Some(CGRect::default()),
            pill_ignoring: false,
            trusted_pill: false,
        }));
        assert_eq!(state.snapshot(), None);
        let hud = Hud {
            ids: [1, 2, 0],
            ids_complete: true,
            panel: None,
            pill: Some(CGRect::default()),
            pill_surface: Some(CGRect::default()),
            pill_ignoring: false,
            trusted_pill: false,
        };
        state.publish(Some(hud));
        let shown = state.snapshot().unwrap();
        assert!(state.post_capture_covered(shown));
        state.publish(Some(Hud {
            ids: [1, 0, 0],
            ids_complete: true,
            panel: None,
            pill: None,
            pill_surface: None,
            pill_ignoring: false,
            trusted_pill: false,
        }));
        assert!(state.post_capture_covered(shown));
        assert!(state.window_retired(shown.1, 2));
        assert!(!state.window_retired(shown.1, 1));
        assert!(!state.window_retired(shown.1, 3));
        state.publish(Some(Hud {
            ids: [1, 2, 3],
            ids_complete: true,
            panel: Some(CGRect::default()),
            pill: Some(CGRect::default()),
            pill_surface: Some(CGRect::default()),
            pill_ignoring: false,
            trusted_pill: false,
        }));
        assert!(!state.post_capture_covered(shown));
        state.publish(None);
        assert!(!state.post_capture_covered(shown));
        state.publish(Some(hud));
        let before = state.snapshot().unwrap();
        state.publish(None);
        assert!(state.post_capture_covered(before));
        assert!(!state.window_retired(shown.1, 2));
        assert!(state.window_retired(before.1, 2));
        state.begin_show();
        assert!(state.snapshot().is_none());
        assert!(!state.window_retired(before.1, 2));
        assert!(!state.post_capture_covered(before));
    }

    #[test]
    fn tray_only_panel_geometry_does_not_block_capture() {
        let mut state = HudState::default();
        let ids = [1, 0, 3];
        state.publish(Some(Hud {
            ids,
            ids_complete: valid_hud(ids, false, true),
            pill: None,
            pill_surface: Some(CGRect::default()),
            pill_ignoring: false,
            trusted_pill: false,
            panel: None,
        }));
        assert!(state.snapshot().is_some());
    }

    #[test]
    fn incomplete_visible_ids_invalidate_a_capture_even_if_the_hud_hides() {
        let mut state = HudState::default();
        let hud = Hud {
            ids: [1, 2, 0],
            ids_complete: true,
            pill: None,
            pill_surface: None,
            pill_ignoring: false,
            trusted_pill: false,
            panel: None,
        };
        state.publish(Some(hud));
        let before = state.snapshot().unwrap();
        state.publish(Some(Hud {
            ids: [1, 0, 0],
            ids_complete: false,
            ..hud
        }));
        state.publish(None);
        assert!(!state.post_capture_covered(before));
    }

    #[test]
    fn command_chords_distinguish_backspace_from_forward_delete() {
        assert_eq!(keycode("Cmd").unwrap(), KeyCode::COMMAND);
        assert_eq!(keycode("C").unwrap(), KeyCode::ANSI_C);
        assert_eq!(keycode("Backspace").unwrap(), KeyCode::DELETE);
        assert_eq!(keycode("Delete").unwrap(), KeyCode::FORWARD_DELETE);
        assert_eq!(keycode("F12").unwrap(), KeyCode::F12);
        assert!(keycode("F0").is_err());
        assert!(keycode("unknown").is_err());
    }
}
