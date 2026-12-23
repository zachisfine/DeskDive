//! Physical-pixel Win32 desktop. No window handles cross thread boundaries.

mod focus;
pub(crate) mod gdi;
mod input;
mod launcher;

use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{Mutex, OnceLock},
};
use windows_sys::{
    Win32::{
        Foundation::{
            GetLastError, HANDLE, HWND, LPARAM, RECT, SetLastError, WAIT_ABANDONED, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{GetAsyncKeyState, IsWindowEnabled, VK_LBUTTON, VK_RBUTTON},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use super::*;
pub(super) use focus::{excluded_class, foreground_identity};
use gdi::{Dib, PhysicalPixels};
pub(crate) use input::{ReviewScrollHit, is_own_input, take_overlay_press, take_overlay_wheel};

pub(crate) const PILL_PROPERTY: PCWSTR = w!("DeskDive.Pill");
/// Published by the HUD only for a displayed scrollable trusted card.
/// Clear on hide, replacement or withdrawal. Ordinary Pill and Panel hits never qualify.
pub(crate) static REVIEW_SCROLL_HIT: Mutex<Option<ReviewScrollHit>> = Mutex::new(None);

pub(crate) type HideHook = Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>;
pub(crate) static VISIBILITY_HOOK: Mutex<Option<HideHook>> = Mutex::new(None);

// Back-to-back VK_PACKET bursts drop or repeat characters in Win11 Notepad; 5 ms still fails, 10 ms holds, 15 ms adds margin.
const TEXT_CHAR_GAP: std::time::Duration = std::time::Duration::from_millis(15);

#[derive(Clone)]
pub struct Win32Desktop {
    core: Arc<DesktopCore>,
    capabilities: Capabilities,
    keys: Arc<Mutex<input::Keys>>,
    scroll_owners: Arc<Mutex<input::ScrollOwners>>,
    launcher: Arc<launcher::Launcher>,
    semantics: Option<Arc<semantic::SemanticCoordinator>>,
}

fn backend(error: io::Error) -> DesktopError {
    DesktopError::Backend(error.to_string())
}

impl Win32Desktop {
    pub fn new() -> Result<Self, DesktopError> {
        let monitoring = input::Hooks::install().is_ok();
        let desktop = Self {
            core: Arc::default(),
            capabilities: Capabilities {
                capture: true,
                capture_exclusion: probe_exclusion(),
                input_injection: true,
                physical_input_monitoring: monitoring,
                keyboard_confirmation: false,
                intervention: monitoring.then_some(crate::desktop::InterventionCapability {
                    source: crate::desktop::InterventionSource::Win32LowLevelHook,
                    relinquishment_bound: std::time::Duration::from_millis(100),
                }),
            },
            keys: Arc::default(),
            scroll_owners: Arc::default(),
            launcher: Arc::new(launcher::Launcher::discover()),
            semantics: semantic::platform(Instant::now()).map(Arc::new),
        };
        desktop.monitors()?;
        // Probe the actual input desktop. A service may have display metrics
        // but no permission to read pixels from the interactive session.
        if let Err(error) = Dib::capture(Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }) && error.kind() != io::ErrorKind::WouldBlock
        {
            return Err(DesktopError::Unavailable(error.to_string()));
        }
        Ok(desktop)
    }

    /// Start one local application without passing arguments to a shell.
    pub async fn launch_app(&self, target: &str) -> Result<(), DesktopError> {
        self.launcher.launch(target).await
    }
}

static APP_LAUNCHER: OnceLock<launcher::Launcher> = OnceLock::new();

/// Start one local application on Windows using cached discovery and `ShellExecuteExW`.
pub async fn launch_app(target: &str) -> Result<(), DesktopError> {
    APP_LAUNCHER
        .get_or_init(launcher::Launcher::discover)
        .launch(target)
        .await
}

fn rect(raw: RECT) -> Rect {
    Rect {
        x: raw.left,
        y: raw.top,
        width: raw.right.abs_diff(raw.left),
        height: raw.bottom.abs_diff(raw.top),
    }
}

unsafe extern "system" fn collect_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> i32 {
    // EnumDisplayMonitors invokes the callback synchronously.
    unsafe { &mut *(data as *mut Vec<HMONITOR>) }.push(monitor);
    1
}

fn monitor_info(monitor: HMONITOR) -> Result<MonitorInfo, DesktopError> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) } == 0 {
        return Err(backend(io::Error::last_os_error()));
    }
    let (mut dpi, mut vertical) = (0, 0);
    let result = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut vertical) };
    if result < 0 || dpi == 0 {
        return Err(DesktopError::Backend(format!(
            "GetDpiForMonitor: {result:#x}"
        )));
    }
    let device = info
        .szDevice
        .split(|&ch| ch == 0)
        .next()
        .unwrap_or_default();
    Ok(MonitorInfo {
        id: String::from_utf16_lossy(device),
        bounds: rect(info.monitorInfo.rcMonitor),
        scale_factor: f64::from(dpi) / 96.0,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        work_area: Some(rect(info.monitorInfo.rcWork)),
    })
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(attributes: *const std::ffi::c_void, owner: i32, name: PCWSTR) -> HANDLE;
    fn WaitForSingleObject(handle: HANDLE, milliseconds: u32) -> u32;
    fn ReleaseMutex(handle: HANDLE) -> i32;
}

/// Owned by the HUD thread while any unprotected window is visible, or by
/// the capture thread through GdiFlush. A remap can wait out an in-flight
/// blit even when its async caller has already cancelled.
pub(crate) struct CaptureGuard(OwnedHandle);

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0.as_raw_handle()) };
    }
}

pub(crate) fn reserve_clean_capture() -> io::Result<CaptureGuard> {
    let handle = unsafe { CreateMutexW(null(), 0, w!("Local\\DeskDive.PassiveAnnotations")) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateMutexW returned a non-null handle owned by this caller.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 1000) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(CaptureGuard(handle)),
        WAIT_TIMEOUT => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Clean capture unavailable while another DeskDive window or capture is active",
        )),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(crate) fn exclude_from_capture(hwnd: HWND) -> bool {
    unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0 && capture_excluded(hwnd) }
}

pub(crate) fn capture_excluded(hwnd: HWND) -> bool {
    let mut actual = WDA_NONE;
    unsafe { GetWindowDisplayAffinity(hwnd, &mut actual) != 0 && actual == WDA_EXCLUDEFROMCAPTURE }
}

fn probe_exclusion() -> bool {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        );
        if hwnd.is_null() {
            return false;
        }
        let excluded = exclude_from_capture(hwnd);
        DestroyWindow(hwnd);
        excluded
    }
}

fn window_class(hwnd: HWND) -> Option<String> {
    let mut class = [0; 256];
    let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    (len > 0).then(|| String::from_utf16_lossy(&class[..len as usize]))
}

fn focused_editable(hwnd: HWND) -> Option<bool> {
    let mut gui = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetGUIThreadInfo(0, &mut gui) == 0 || gui.hwndActive != hwnd || gui.hwndFocus.is_null() {
            return None;
        }
        let focus = gui.hwndFocus;
        if gui.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE | GUI_INMOVESIZE)
            != 0
            || IsWindowEnabled(focus) == 0
        {
            return Some(false);
        }
        let class = window_class(focus)?.to_ascii_lowercase();
        if class == "scintilla" {
            const SCI_GETREADONLY: u32 = 2140;
            let mut readonly = 0;
            let ok = SendMessageTimeoutW(
                focus,
                SCI_GETREADONLY,
                0,
                0,
                SMTO_ABORTIFHUNG,
                50,
                &mut readonly,
            );
            return (ok != 0).then_some(readonly == 0);
        }
        if class == "edit" || class.starts_with("richedit") {
            SetLastError(0);
            let style = GetWindowLongW(focus, GWL_STYLE);
            return win32_plan::edit_style_editable(style, GetLastError());
        }
        Some(false)
    }
}

pub(crate) fn enumerate_monitors() -> Result<Vec<MonitorInfo>, DesktopError> {
    enumerate_topology().map(|(monitors, _)| monitors)
}

pub(super) fn enumerate_topology() -> Result<(Vec<MonitorInfo>, u64), DesktopError> {
    let _pixels = PhysicalPixels::enter().map_err(backend)?;
    let mut handles: Vec<HMONITOR> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect_monitor),
            (&raw mut handles) as LPARAM,
        )
    };
    if ok == 0 || handles.is_empty() {
        return Err(DesktopError::Unavailable(format!(
            "EnumDisplayMonitors: {}",
            io::Error::last_os_error()
        )));
    }
    let mut monitors = handles
        .into_iter()
        .map(monitor_info)
        .collect::<Result<Vec<_>, _>>()?;
    let revision = win32_plan::scope_displays(&mut monitors);
    Ok((monitors, revision))
}

impl Driver for Win32Desktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn supports_bounded_hold(&self) -> bool {
        // PressedKeys retains every failed up. DesktopBackend also requires
        // live physical monitoring and an intervention bound.
        true
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        enumerate_monitors()
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        // The blocking reader can outlive a cancelled observe() future. Nest
        // its own acknowledgement with Work/Watcher, also covering direct reads.
        let hook = VISIBILITY_HOOK.lock().unwrap().clone();
        let read = || {
            Dib::capture(bounds).map_err(|e| {
                if e.kind() == io::ErrorKind::WouldBlock {
                    DesktopError::Unavailable(e.to_string())
                } else {
                    backend(e)
                }
            })
        };
        let Some(hook) = hook else { return read() };
        let result = hook(true)
            .map_err(DesktopError::Unavailable)
            .and_then(|()| read());
        hook(false).map_err(DesktopError::Unavailable)?;
        result
    }

    fn probe_app_exclusion(&self, source: Rect, excluded_apps: &[String]) -> AppCoverage {
        focus::app_coverage(source, excluded_apps)
    }

    fn active_window(
        &self,
        apps: &[String],
    ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
        let _pixels = PhysicalPixels::enter().map_err(backend)?;
        Ok(foreground_identity()
            .filter(|(hwnd, identity)| {
                !semantic::app_excluded(apps, || identity.app.as_deref())
                    && !focus::excluded_class(*hwnd, apps)
            })
            .map(|(hwnd, identity)| {
                (
                    WindowInfo {
                        editable: focused_editable(hwnd),
                        id: identity.id.clone(),
                        title: focus::window_title(hwnd),
                        app: identity.app.clone(),
                        bounds: focus::outer_bounds(hwnd),
                    },
                    identity,
                )
            }))
    }

    fn hit_test(&self, point: (i32, i32), _: &WindowIdentity) -> Option<WindowIdentity> {
        let _pixels = PhysicalPixels::enter().ok()?;
        focus::hit(point)
    }

    fn button_needs_release(&self, _: MouseButton) -> bool {
        true
    }

    fn visible_frame_bounds(&self, window: &WindowInfo) -> Option<Rect> {
        focus::visible_frame_bounds(&window.id)
    }

    fn preflight_target<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        Box::pin(async move {
            let id = target.observation.observation_id.get();
            if target.evidence.binding != self.binding().reference
                || target.evidence.source_revision != self.source_revision(id)
            {
                return CheckResult::Changed;
            }
            let Some(frame) = self
                .core
                .metadata()
                .into_iter()
                .find(|m| m.observation_id == id)
            else {
                return CheckResult::Unavailable;
            };
            let Ok(monitors) = self.monitors() else {
                return CheckResult::Unavailable;
            };
            if frame.monitors != monitors {
                return CheckResult::Changed;
            }
            focus::preflight(target)
        })
    }

    fn dispatch_url<'a>(
        &'a self,
        url: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<crate::control::DispatchDisposition, DesktopError>> {
        Box::pin(launcher::dispatch_url(url, cancel))
    }

    async fn text_entry_evidence(&self) -> Result<TextEntryEvidence, DesktopError> {
        use semantic::SemanticProvider;
        let Some(provider) = &self.semantics else {
            return Ok(TextEntryEvidence::Unavailable);
        };
        Ok(match provider.focused_entry().await {
            Ok(entry) if entry.sample.state == EntryState::Protected => {
                TextEntryEvidence::Protected.sampled_in(entry.window)
            }
            Ok(entry)
                if entry.sample.state == EntryState::Clear
                    && foreground_identity()
                        .is_some_and(|(_, live)| Some(live) == entry.window) =>
            {
                TextEntryEvidence::Clear.sampled_in(entry.window)
            }
            _ => TextEntryEvidence::Unavailable,
        })
    }

    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let pixels = PhysicalPixels::enter().map_err(backend)?;
        let point = pixels.cursor().map_err(backend)?;
        let swapped = input::buttons_swapped();
        let held = |button| {
            let vk = match win32_plan::physical_button(button, swapped) {
                MouseButton::Right => VK_RBUTTON,
                _ => VK_LBUTTON,
            };
            unsafe { GetAsyncKeyState(vk.into()) < 0 }
        };
        Ok(Some((
            point.x,
            point.y,
            held(MouseButton::Left),
            held(MouseButton::Right),
        )))
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        input::move_to(x, y)
    }

    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        input::button(button, pressed)
    }

    fn click_count(&self, count: u8) {
        input::click_count(count)
    }

    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        input::wheel(delta)
    }

    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        self.keys.lock().unwrap().set(key, pressed)
    }

    fn key_needs_release(&self, key: &str) -> bool {
        self.keys.lock().unwrap().held(key)
    }

    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        for (index, ch) in text.chars().enumerate() {
            if index > 0 {
                tokio::time::sleep(TEXT_CHAR_GAP).await;
            }
            input::type_char(ch)?;
        }
        Ok(())
    }

    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        input::events(self.scroll_owners.clone())
    }

    fn review_scroll_owner(&self, event: &InputEvent) -> Option<u64> {
        let displayed = *REVIEW_SCROLL_HIT.lock().ok()?;
        self.scroll_owners.lock().ok()?.take(event, displayed)
    }

    fn caps(&self) -> Capabilities {
        self.capabilities
    }

    async fn list_windows(&self) -> Result<Option<Vec<FocusCandidate>>, DesktopError> {
        focus::list_windows().await
    }

    async fn focus_window_by_id(&self, id: &str) -> Result<bool, DesktopError> {
        focus::focus_window_by_id(id).await
    }
}
