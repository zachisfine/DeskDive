//! Quartz places screens in points. The model, frame and HUD use backing pixels.
use super::objc::{Pool, class, msg};
use super::*;
use core_graphics::image::CGImage;
use core_graphics::{
    base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast},
    color_space::CGColorSpace,
    context::CGContext,
    display::{CFArray, CGDisplay, CGSize},
    window,
};
use foreign_types::ForeignType;
use std::ffi::{CStr, c_char};
use std::ptr::NonNull;

#[derive(Clone, Copy)]
pub(crate) struct Screen {
    pub(crate) points: CGRect,
    pub(crate) pixels: Rect,
    pub(crate) scale: f64,
    pub(crate) id: u32,
    primary: bool,
}

impl Screen {
    pub(crate) fn info(&self) -> MonitorInfo {
        MonitorInfo {
            id: self.id.to_string(),
            bounds: self.pixels,
            primary: self.primary,
            scale_factor: self.scale,
            work_area: None,
        }
    }

    pub(crate) fn to_point(self, x: i32, y: i32) -> CGPoint {
        CGPoint::new(
            self.points.origin.x + f64::from(x - self.pixels.x) / self.scale,
            self.points.origin.y + f64::from(y - self.pixels.y) / self.scale,
        )
    }

    pub(super) fn to_pixels(self, p: CGPoint) -> (i32, i32) {
        (
            self.pixels.x + ((p.x - self.points.origin.x) * self.scale).floor() as i32,
            self.pixels.y + ((p.y - self.points.origin.y) * self.scale).floor() as i32,
        )
    }
}

// Preserve adjacent display edges. Multiplying a global origin by the local
// scale would overlap a 1x screen immediately to the right of a Retina screen.
fn layout(screens: &mut [Screen], horizontal: bool) {
    let axis = |s: &Screen| {
        let r = s.points;
        if horizontal {
            (r.origin.x, r.size.width)
        } else {
            (r.origin.y, r.size.height)
        }
    };
    screens.sort_by(|a, b| axis(a).0.total_cmp(&axis(b).0));
    let mut offsets = Vec::new();
    let mut origin = 0;
    for s in &mut *screens {
        let (start, size) = axis(s);
        let shift = offsets
            .iter()
            .filter_map(|&(end, offset)| (end <= start).then_some(offset))
            .fold(0., f64::max);
        let pixel = (start + shift).round() as i32;
        if s.primary {
            origin = pixel;
        }
        if horizontal {
            s.pixels.x = pixel;
        } else {
            s.pixels.y = pixel;
        }
        offsets.push((start + size, shift + size * (s.scale - 1.)));
    }
    for s in screens {
        if horizontal {
            s.pixels.x -= origin;
        } else {
            s.pixels.y -= origin;
        }
    }
}

pub(crate) fn screens() -> Result<Vec<Screen>, DesktopError> {
    let mut screens = Vec::new();
    for id in CGDisplay::active_displays()
        .map_err(|e| DesktopError::Unavailable(format!("CGGetActiveDisplayList ({e})")))?
    {
        let d = CGDisplay::new(id);
        if d.mirrors_display() != 0 {
            continue;
        }
        let points = d.bounds();
        let mode = d
            .display_mode()
            .ok_or_else(|| DesktopError::Unavailable(format!("CGDisplayCopyDisplayMode ({id})")))?;
        let scale = mode.pixel_width() as f64 / mode.width() as f64;
        screens.push(Screen {
            id,
            primary: d.is_main(),
            points,
            scale,
            pixels: Rect {
                x: 0,
                y: 0,
                width: (points.size.width * scale).round() as u32,
                height: (points.size.height * scale).round() as u32,
            },
        });
    }
    if screens.is_empty() {
        return Err(DesktopError::Unavailable(
            "CGGetActiveDisplayList (empty)".into(),
        ));
    }
    layout(&mut screens, true);
    layout(&mut screens, false);
    screens.sort_by_key(|s| (!s.primary, s.id));
    Ok(screens)
}

#[repr(C)]
struct Screenshot {
    display: u32,
    width: u32,
    height: u32,
    image: Option<NonNull<core_graphics::sys::CGImage>>,
}

impl Screenshot {
    fn new(screen: &Screen) -> Self {
        Self {
            display: screen.id,
            width: screen.pixels.width,
            height: screen.pixels.height,
            image: None,
        }
    }

    fn take_image(&mut self) -> Option<CGImage> {
        // A successful bridge call transfers one retained reference.
        self.image
            .take()
            .map(|image| unsafe { CGImage::from_ptr(image.as_ptr()) })
    }
}

impl Drop for Screenshot {
    fn drop(&mut self) {
        drop(self.take_image());
    }
}

unsafe extern "C" {
    fn dd_has_screenshots() -> bool;
    fn dd_screenshots(
        screens: *mut Screenshot,
        count: usize,
        ids: *const u32,
        excluded_count: usize,
        generation: u64,
        failed_display: *mut u32,
    ) -> i64;
}

use super::filter::{FilterCacheState, active_ids};

#[unsafe(no_mangle)]
extern "C" fn dd_filter_covers(old: FilterCacheState, next: FilterCacheState) -> bool {
    old.covers(next)
}

#[unsafe(no_mangle)]
extern "C" fn dd_hud_window_retired(generation: u64, id: u32) -> bool {
    HUD.lock()
        .is_ok_and(|hud| hud.window_retired(generation, id))
}

#[unsafe(no_mangle)]
extern "C" fn dd_hud_filter_current(key: FilterCacheState) -> bool {
    HUD.lock()
        .is_ok_and(|hud| hud.post_capture_covered((key.ids, key.generation)))
}

fn screenshots(
    screens: &mut [Screenshot],
    ids: [u32; 3],
    generation: u64,
) -> Result<(), DesktopError> {
    let (ids, count) = active_ids(ids);
    let mut failed_display = 0;
    // The bridge copies its inputs and transfers images only when the batch succeeds.
    let status = unsafe {
        dd_screenshots(
            screens.as_mut_ptr(),
            screens.len(),
            ids.as_ptr(),
            count,
            generation,
            &mut failed_display,
        )
    };
    let message = match (status, failed_display) {
        (i64::MIN, _) => "ScreenCaptureKit: incomplete HUD window exclusion".into(),
        (0, 0) => return Ok(()),
        (status, 0) => format!("ScreenCaptureKit capture (error {status})"),
        (status, display) => format!("ScreenCaptureKit display {display} (error {status})"),
    };
    Err(DesktopError::Backend(message))
}

pub(crate) fn capture_capabilities() -> (bool, bool) {
    if !ScreenCaptureAccess.preflight() {
        return (false, false);
    }
    // Do not synchronously capture on the AppKit thread during HUD setup.
    if unsafe { dd_has_screenshots() } {
        return (true, true);
    }
    let sample = CGRect::new(&CGPoint::default(), &CGSize::new(1., 1.));
    let direct = CGDisplay::main().image_for_rect(sample).is_some();
    let filtered = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
        .and_then(|ids| {
            window::create_image_from_array(
                sample,
                ids.into_untyped(),
                window::kCGWindowImageBestResolution,
            )
        })
        .is_some();
    (direct, filtered)
}

pub(super) fn capture(screens: &[Screen], bounds: Rect) -> Result<RgbaImage, DesktopError> {
    let check_access = || require_permission(ScreenCaptureAccess.preflight(), "Screen Recording");
    check_access()?;
    let before =
        HUD.lock().unwrap().snapshot().ok_or_else(|| {
            DesktopError::Backend("HUD window IDs unavailable for capture".into())
        })?;
    let (excluded, generation) = before;
    let frame = capture_displays(screens, bounds, excluded, generation).or_else(|error| {
        // Access can be revoked while the native batch is in flight.
        check_access()?;
        Err(error)
    })?;
    if !HUD.lock().unwrap().post_capture_covered(before) {
        return Err(DesktopError::Backend(
            "HUD windows changed during capture".into(),
        ));
    }
    Ok(frame)
}

fn capture_displays(
    screens: &[Screen],
    bounds: Rect,
    excluded: [u32; 3],
    generation: u64,
) -> Result<RgbaImage, DesktopError> {
    let selected = screens
        .iter()
        .filter(|s| bounds.contains(s.pixels.x, s.pixels.y));
    if unsafe { dd_has_screenshots() } {
        let mut targets = selected.clone().map(Screenshot::new);
        let mut first = targets.next();
        let mut batch;
        let requests = if let Some(second) = targets.next() {
            batch = Vec::with_capacity(screens.len());
            batch.extend(first);
            batch.push(second);
            batch.extend(targets);
            batch.as_mut_slice()
        } else {
            first.as_mut_slice()
        };
        screenshots(requests, excluded, generation)?;
        return compose_screenshots(bounds, selected, requests);
    }

    let windows = if excluded != [0; 3] {
        // Window IDs are stored as pointer-sized values, not CFNumbers.
        let mut ids = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
            .ok_or_else(|| DesktopError::Backend("CGWindowListCreate".into()))?
            .get_all_values();
        ids.retain(|id| !excluded.contains(&(*id as usize as u32)));
        Some(CFArray::from_copyable(&ids))
    } else {
        None
    };
    compose(
        bounds,
        selected.map(|s| {
            let image = if let Some(windows) = &windows {
                window::create_image_from_array(
                    s.points,
                    windows.to_untyped(),
                    window::kCGWindowImageBestResolution,
                )
            } else {
                CGDisplay::new(s.id).image()
            }
            .ok_or_else(|| DesktopError::Backend(format!("Quartz display capture ({})", s.id)))?;
            Ok((s.pixels, image))
        }),
    )
}

fn compose_screenshots<'a>(
    bounds: Rect,
    screens: impl Iterator<Item = &'a Screen>,
    requests: &mut [Screenshot],
) -> Result<RgbaImage, DesktopError> {
    compose(
        bounds,
        screens.zip(requests).map(|(screen, request)| {
            let image = request.take_image().ok_or_else(|| {
                DesktopError::Backend(format!("Missing ScreenCaptureKit display {}", screen.id))
            })?;
            if image.width() != screen.pixels.width as usize
                || image.height() != screen.pixels.height as usize
            {
                return Err(DesktopError::Backend(format!(
                    "ScreenCaptureKit display {} changed size during capture",
                    screen.id
                )));
            }
            Ok((screen.pixels, image))
        }),
    )
}

fn compose(
    bounds: Rect,
    images: impl IntoIterator<Item = Result<(Rect, CGImage), DesktopError>>,
) -> Result<RgbaImage, DesktopError> {
    let mut frame = RgbaImage::new(bounds.width, bounds.height);
    // The context borrows the frame allocation, and is dropped before the frame is returned.
    let context = CGContext::create_bitmap_context(
        Some(frame.as_mut_ptr().cast()),
        bounds.width as usize,
        bounds.height as usize,
        8,
        bounds.width as usize * 4,
        &CGColorSpace::create_device_rgb(),
        kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
    );
    for image in images {
        let (b, image) = image?;
        let offset = CGPoint::new(
            f64::from(b.x - bounds.x),
            f64::from(bounds.height) - f64::from(b.y - bounds.y) - f64::from(b.height),
        );
        context.draw_image(
            CGRect::new(&offset, &CGSize::new(b.width.into(), b.height.into())),
            &image,
        );
    }
    drop(context);
    Ok(frame)
}

unsafe extern "C" {
    fn CGRectMakeWithDictionaryRepresentation(value: CFRef, rect: *mut CGRect) -> bool;
}

// NSRunningApplication and its NSString are autoreleased. Copy the identifier
// while the calling thread's pool is still alive. Never substitute an owner name.
pub(super) fn bundle_id(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    unsafe {
        let app = msg!(class(c"NSRunningApplication"), c"runningApplicationWithProcessIdentifier:", objc::Id, i32 => pid);
        if app.is_null() || msg!(app, c"processIdentifier", i32) != pid {
            return None;
        }
        let bundle = msg!(app, c"bundleIdentifier", objc::Id);
        let text = msg!(bundle, c"UTF8String", *const c_char);
        if text.is_null() {
            return None;
        }
        let id = CStr::from_ptr(text).to_str().ok()?;
        (!id.trim().is_empty()).then(|| id.to_owned())
    }
}

fn window_rect(dict: CFRef) -> Option<CGRect> {
    unsafe {
        let value = CFDictionaryGetValue(dict, window::kCGWindowBounds.cast());
        let mut rect = CGRect::default();
        (!value.is_null()
            && CGRectMakeWithDictionaryRepresentation(value, &mut rect)
            && rect.origin.x.is_finite()
            && rect.origin.y.is_finite()
            && rect.size.width.is_finite()
            && rect.size.height.is_finite()
            && !rect.is_empty())
        .then_some(rect)
    }
}

pub(super) fn pixel_bounds(screens: &[Screen], rect: CGRect) -> Option<Rect> {
    let screen = screens.iter().find(|s| s.points.is_intersects(&rect))?;
    let (x, y) = screen.to_pixels(rect.origin);
    Some(Rect {
        x,
        y,
        width: (rect.size.width * screen.scale).round() as u32,
        height: (rect.size.height * screen.scale).round() as u32,
    })
}

fn window_coverage(
    apps: &[String],
    intersects: Option<bool>,
    identify: impl FnOnce() -> Option<String>,
) -> AppCoverage {
    if apps.is_empty() || intersects == Some(false) {
        return AppCoverage::Covered;
    }
    if intersects.is_none() {
        return AppCoverage::Uncertain;
    }
    match identify() {
        Some(id) if !id.trim().is_empty() => {
            if semantic::app_excluded(apps, || Some(id)) {
                AppCoverage::Excluded
            } else {
                AppCoverage::Covered
            }
        }
        _ => AppCoverage::Uncertain,
    }
}

pub(super) fn app_coverage(source: Rect, apps: &[String]) -> AppCoverage {
    if apps.is_empty() {
        return AppCoverage::Covered;
    }
    let _pool = Pool::new();
    let Ok(displays) = screens() else {
        return AppCoverage::Uncertain;
    };
    let virtual_bounds = CoordinateMapper::new(displays.iter().map(Screen::info).collect())
        .and_then(|m| m.bounds(None));
    if !ScreenCaptureAccess.preflight()
        || !(displays.iter().any(|s| s.pixels == source) || virtual_bounds.ok() == Some(source))
    {
        return AppCoverage::Uncertain;
    }
    // Include untitled, floating and desktop windows. Test the whole display
    // in Quartz points, matching capture_displays' backing-pixel selection.
    let Some(list) = window::copy_window_info(window::kCGWindowListOptionOnScreenOnly, 0) else {
        return AppCoverage::Uncertain;
    };
    if list.is_empty() {
        return AppCoverage::Uncertain;
    }
    let mut coverage = AppCoverage::Covered;
    for dict in &list {
        let intersects = window_rect(*dict).map(|rect| {
            displays
                .iter()
                .any(|s| source.contains(s.pixels.x, s.pixels.y) && s.points.is_intersects(&rect))
        });
        match window_coverage(apps, intersects, || unsafe {
            let owner = CFDictionaryGetValue(*dict, window::kCGWindowOwnerPID.cast());
            bundle_id(msg!(owner, c"intValue", i32))
        }) {
            AppCoverage::Excluded => return AppCoverage::Excluded,
            AppCoverage::Uncertain => coverage = AppCoverage::Uncertain,
            AppCoverage::Covered => {}
        }
    }
    coverage
}

// Ordinary capture samples Quartz ordering only. NSWorkspace may be stale on a
// capture worker, and AXFocusedApplication can hang even with a messaging timeout.
// AX focus checks run on the independent entry worker. Recording separately polls
// Secure Event Input and AXSecureTextField in protected::is_protected_input_active.
pub(super) fn active_window(
    screens: &[Screen],
    apps: &[String],
) -> Option<(WindowInfo, WindowIdentity)> {
    front_window(screens, apps, None, true)
}

// Quartz returns front-to-back dictionaries. For an effect edge, every window
// above the foreground that covers the actual anchor is a potential occluder.
pub(super) fn front_window(
    screens: &[Screen],
    apps: &[String],
    anchor: Option<CGPoint>,
    capture: bool,
) -> Option<(WindowInfo, WindowIdentity)> {
    let _pool = Pool::new();
    let list = window::copy_window_info(
        window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
        0,
    )?;
    for dict in &list {
        unsafe {
            let value = |key| CFDictionaryGetValue(*dict, key);
            let layer = value(window::kCGWindowLayer.cast());
            if layer.is_null() {
                return None;
            }
            if msg!(layer, c"intValue", i32) != 0 {
                if let Some(p) = anchor
                    && window_rect(*dict)?.contains(&p)
                {
                    // Only the canvas is permanently mouse-transparent. A
                    // visible Pill or panel can still intercept the press.
                    let id = msg!(
                        value(window::kCGWindowNumber.cast()),
                        c"unsignedIntValue",
                        u32
                    );
                    let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
                    if id == 0
                        || pid as u32 != std::process::id()
                        || HUD.lock().ok()?.snapshot()?.0[0] != id
                    {
                        return None;
                    }
                }
                continue;
            }
            let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
            let id = msg!(
                value(window::kCGWindowNumber.cast()),
                c"unsignedIntValue",
                u32
            );
            if pid <= 0 || id == 0 {
                return None;
            }
            let rect = window_rect(*dict)?;
            if !capture {
                let workspace = msg!(class(c"NSWorkspace"), c"sharedWorkspace", objc::Id);
                let front = msg!(workspace, c"frontmostApplication", objc::Id);
                if msg!(front, c"processIdentifier", i32) != pid
                    || anchor.is_some_and(|p| !rect.contains(&p))
                {
                    return None;
                }
            }
            let string = |key| {
                let text = msg!(value(key), c"UTF8String", *const c_char);
                (!text.is_null()).then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
            };
            let app = if apps.is_empty() {
                string(window::kCGWindowOwnerName.cast())
            } else {
                Some(bundle_id(pid)?)
            };
            if semantic::app_excluded(apps, || app.as_deref()) {
                return None;
            }
            let info = WindowInfo {
                editable: None,
                id: id.to_string(),
                title: if capture {
                    string(window::kCGWindowName.cast()).unwrap_or_default()
                } else {
                    String::new()
                },
                app,
                bounds: pixel_bounds(screens, rect),
            };
            let identity = WindowIdentity {
                process_id: Some(pid as u32),
                ..WindowIdentity::from(&info)
            };
            return Some((info, identity));
        }
    }
    None
}

pub(super) fn preflight(driver: &MacDesktop, target: &TargetBinding) -> CheckResult {
    let Ok(displays) = screens() else {
        return CheckResult::Unavailable;
    };
    let Some(pin) = driver
        .core
        .metadata()
        .into_iter()
        .find(|m| m.observation_id == target.observation.observation_id.get())
    else {
        return CheckResult::Unavailable;
    };
    if !displays.iter().map(Screen::info).eq(pin.monitors) {
        return CheckResult::Changed;
    }
    let point = match target.anchor {
        Some((x, y)) => {
            let Some(display) = displays.iter().find(|s| s.pixels.contains(x, y)) else {
                return CheckResult::Changed;
            };
            Some(display.to_point(x, y))
        }
        None => None,
    };
    let Some((window, identity)) = front_window(&displays, driver.exclusions(), point, false)
    else {
        return CheckResult::Unavailable;
    };
    let binding = driver.binding();
    let live = SurfaceEvidence {
        binding: binding.reference,
        topology_revision: target.evidence.topology_revision,
        layout_revision: target.evidence.layout_revision,
        source_revision: driver.source_revision(pin.observation_id),
        foreground: Some(identity.clone()),
        geometry: window.bounds.map(|outer_bounds| WindowGeometry {
            outer_bounds,
            visible_frame_bounds: None,
        }),
        hit: point.map(|_| identity),
    };
    let sampled = target.anchor.map(|anchor| viewport::ResolvedPoint {
        anchor,
        region: None,
    });
    target.check(binding.kind, None, &live, sampled.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_uses_native_ids_for_every_intersecting_window() {
        use AppCoverage::*;
        let apps = ["com.example.Private".to_string()];
        let no_probe = || panic!("unnecessary bundle ID lookup");
        assert_eq!(window_coverage(&[], None, no_probe), Covered);
        assert_eq!(window_coverage(&apps, Some(false), no_probe), Covered);
        assert_eq!(window_coverage(&apps, None, no_probe), Uncertain);
        for id in [None, Some(" "), Some("")] {
            assert_eq!(
                window_coverage(&apps, Some(true), || id.map(str::to_owned)),
                Uncertain
            );
        }
        for (id, expected) in [
            ("com.example.private", Excluded),
            ("com.example.Private2", Covered),
        ] {
            assert_eq!(
                window_coverage(&apps, Some(true), || Some(id.into())),
                expected
            );
        }
    }

    #[test]
    #[ignore = "requires Accessibility and open Finder and TextEdit windows, changes focus"]
    fn capture_worker_tracks_frontmost_application_changes() {
        let displays = screens().unwrap();
        let mut previous = None;
        let mut first = None;
        for name in ["Finder", "TextEdit", "Finder"] {
            assert!(
                std::process::Command::new("open")
                    .args(["-a", name])
                    .status()
                    .unwrap()
                    .success()
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let app = loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if let Some(app) = active_window(&displays, &[]).and_then(|(w, _)| w.app)
                    && previous.as_ref() != Some(&app)
                {
                    break app;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "stale focus after {name}"
                );
            };
            first.get_or_insert_with(|| app.clone());
            previous = Some(app);
        }
        assert_eq!(previous, first);
    }

    const FIXTURE_BOUNDS: Rect = Rect {
        x: -2,
        y: -1,
        width: 6,
        height: 4,
    };

    fn fixture_screens() -> [Screen; 2] {
        let left = Rect {
            width: 3,
            height: 2,
            ..FIXTURE_BOUNDS
        };
        let right = Rect {
            x: 0,
            y: 0,
            width: 3,
            height: 3,
        };
        [(1, left), (2, right)].map(|(id, pixels)| Screen {
            id,
            pixels,
            points: CGRect::default(),
            scale: 1.,
            primary: id == 1,
        })
    }

    #[repr(C)]
    #[derive(Default)]
    struct CaptureStats {
        lookups: u32,
        starts: u32,
        excluded: [u32; 2],
        completed: u32,
        late: u32,
        failure: u32,
        wait_timed_out: u32,
        cached_displays: u32,
        newer_status: i64,
        newest_status: i64,
    }

    #[repr(u32)]
    #[derive(Clone, Copy, Debug)]
    enum Scenario {
        Success,
        LateImage,
        LateSignal,
        DisplayError,
        HidePanel,
        MissingPanel,
        LateContent,
        Concurrent,
        HidePanelDuringLookup,
        RetiredPanel,
        UnrequestedDisplay,
        StaleCacheLookup,
        PartialLookupTimeout,
        WarmTimeout,
        WarmReverseTimeout,
        WarmDisplayTimeout,
        OlderTimeoutAfterReuse,
        OlderTimeoutAfterPartialReuse,
        RestoreAfterEviction,
        RestorePartialAfterEviction,
        SkipRestoreAfterHudChange,
        SkipRestoreAfterReplacement,
        SkipStalePublication,
        MissingDisplay,
        SkipRestoreAfterNewerFailure,
        AtDeadline,
        SingleDisplay,
        PartialSubmissionTimeout,
        LookupError,
        MissingContent,
        ImageWithError,
    }

    #[link(name = "deskdive_capture_fixture", kind = "static")]
    unsafe extern "C" {
        fn dd_test_filter_orders_uses_by_batch() -> bool;
        fn dd_test_capture(
            screens: *mut Screenshot,
            images: *const *mut core_graphics::sys::CGImage,
            ids: *const u32,
            excluded_count: usize,
            scenario: Scenario,
            stats: *mut CaptureStats,
        ) -> i64;
    }

    fn fixture_capture(ids: [u32; 3], scenario: Scenario) -> (i64, CaptureStats, [Screenshot; 2]) {
        let tile = |screen: &Screen, red, blue| {
            let width = screen.pixels.width as usize;
            let height = screen.pixels.height as usize;
            let context = CGContext::create_bitmap_context(
                None,
                width,
                height,
                8,
                width * 4,
                &CGColorSpace::create_device_rgb(),
                kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
            );
            context.set_rgb_fill_color(red, 0., blue, 1.);
            context.fill_rect(CGRect::new(
                &CGPoint::default(),
                &CGSize::new(width as f64, height as f64),
            ));
            context.create_image().unwrap()
        };
        let displays = fixture_screens();
        let images = [tile(&displays[0], 1., 0.), tile(&displays[1], 0., 1.)];
        capture_images(ids, scenario, images)
    }

    fn capture_images(
        ids: [u32; 3],
        scenario: Scenario,
        images: [CGImage; 2],
    ) -> (i64, CaptureStats, [Screenshot; 2]) {
        let mut requests = fixture_screens().each_ref().map(Screenshot::new);
        let (ids, count) = active_ids(ids);
        let mut stats = CaptureStats::default();
        let status = unsafe {
            dd_test_capture(
                requests.as_mut_ptr(),
                images.each_ref().map(CGImage::as_ptr).as_ptr(),
                ids.as_ptr(),
                count,
                scenario,
                &mut stats,
            )
        };
        (status, stats, requests)
    }

    #[test]
    fn consecutive_batches_release_native_images_on_success_timeout_and_error() {
        use core_graphics::{base::kCGRenderingIntentDefault, data_provider::CGDataProvider};

        for (scenario, status, starts) in [
            (Scenario::Success, 0, 2),
            (Scenario::SingleDisplay, 0, 1),
            (Scenario::Concurrent, 0, 2),
            (Scenario::LateImage, 60, 2),
            (Scenario::DisplayError, 42, 2),
            (Scenario::ImageWithError, 42, 2),
            (Scenario::LateSignal, 0, 2),
        ] {
            // CGDataProvider releases its Arc when the last image reference is dropped.
            let pixels = Arc::new([0u8; 3 * 3 * 4]);
            let images = fixture_screens().map(|screen| {
                let width = screen.pixels.width as usize;
                CGImage::new(
                    width,
                    screen.pixels.height as usize,
                    8,
                    32,
                    width * 4,
                    &CGColorSpace::create_device_rgb(),
                    kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
                    &CGDataProvider::from_buffer(pixels.clone()),
                    false,
                    kCGRenderingIntentDefault,
                )
            });
            let (actual, stats, requests) = capture_images([0; 3], scenario, images);
            assert_eq!(actual, status);
            assert_eq!(
                (stats.lookups, stats.starts, stats.excluded),
                (1, starts, [0, 0])
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| request.image.is_some())
                    .count(),
                if status == 0 { starts as usize } else { 0 },
                "{scenario:?}"
            );
            drop(requests);
            assert_eq!(Arc::strong_count(&pixels), 1);
        }
    }

    #[test]
    fn capture_fixture_rejects_resized_display_without_stretching_pixels() {
        let (status, _, mut requests) = fixture_capture([1, 2, 0], Scenario::Success);
        assert_eq!(status, 0);
        let mut displays = fixture_screens();
        displays[0].pixels.width += 1;
        assert!(matches!(
            compose_screenshots(FIXTURE_BOUNDS, displays.iter(), &mut requests),
            Err(DesktopError::Backend(message)) if message.contains("display 1 changed size")
        ));
    }

    #[test]
    fn capture_fixture_preserves_pixels_and_excludes_both_hud_windows() {
        let expected = RgbaImage::from_fn(6, 4, |x, y| {
            image::Rgba(if (2..5).contains(&x) && y >= 1 {
                [0, 0, 255, 255]
            } else if x < 3 && y < 2 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 0]
            })
        });
        for scenario in [
            Scenario::Success,
            Scenario::LateSignal,
            Scenario::Concurrent,
        ] {
            let (status, stats, mut requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 0);
            assert_eq!((stats.lookups, stats.starts, stats.completed), (1, 2, 2));
            let delayed = u32::from(matches!(scenario, Scenario::LateSignal));
            assert_eq!(
                (stats.wait_timed_out, stats.late),
                (delayed, delayed),
                "{scenario:?}"
            );
            assert_eq!(stats.excluded, [0b011; 2]);
            let frame =
                compose_screenshots(FIXTURE_BOUNDS, fixture_screens().iter(), &mut requests)
                    .unwrap();
            assert_eq!(frame, expected);
        }
    }

    #[test]
    fn cached_filters_cover_ordered_out_panel_and_hidden_hud() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::HidePanel);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (1, 6, [7; 2])
        );
    }

    #[test]
    fn fresh_filters_find_a_panel_ordered_out_during_lookup() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::HidePanelDuringLookup);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (1, 2, [7; 2])
        );
    }

    #[test]
    fn a_partial_cache_miss_can_skip_a_retired_panel() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::RetiredPanel);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (2, 4, [7, 3])
        );
    }

    #[test]
    fn cache_misses_only_build_filters_for_requested_displays() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::UnrequestedDisplay);
        assert_eq!(status, 0);
        assert_eq!((stats.lookups, stats.starts), (1, 2));
    }

    #[test]
    fn a_stale_lookup_keeps_newer_cached_filters() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::StaleCacheLookup);
        assert_eq!(status, 0);
        assert_eq!((stats.lookups, stats.starts), (2, 6));
    }

    #[test]
    fn a_lookup_failure_preserves_unused_cached_filters() {
        for (scenario, expected) in [
            (Scenario::PartialLookupTimeout, 60),
            (Scenario::LookupError, 43),
            (Scenario::MissingContent, 5),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), (expected, 0), "{scenario:?}");
            assert_eq!(
                (stats.lookups, stats.starts, stats.cached_displays),
                (2, 2, 0b01),
                "{scenario:?}"
            );
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn a_missing_display_on_a_partial_cache_hit_starts_no_capture() {
        const ENODEV: i64 = 19;
        let (status, stats, requests) = fixture_capture([1, 2, 0], Scenario::MissingDisplay);
        assert_eq!((status, stats.failure), (ENODEV, 2));
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (2, 2, 0b01)
        );
        assert!(requests.iter().all(|request| request.image.is_none()));
    }

    #[test]
    fn a_capture_timeout_evicts_only_the_pending_or_failed_display_filters() {
        for (scenario, failure, starts, cached) in [
            (Scenario::WarmTimeout, 0, 4, 0b01),
            (Scenario::WarmReverseTimeout, 0, 4, 0b10),
            (Scenario::WarmDisplayTimeout, 2, 4, 0b01),
            (Scenario::PartialSubmissionTimeout, 0, 3, 0b10),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), (60, failure), "{scenario:?}");
            assert_eq!((stats.lookups, stats.starts), (1, starts), "{scenario:?}");
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn an_older_timeout_keeps_filters_used_successfully_by_a_newer_capture() {
        for (scenario, newer_status, cached) in [
            (Scenario::OlderTimeoutAfterReuse, 0, 0b11),
            (Scenario::OlderTimeoutAfterPartialReuse, 60, 0b01),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 60, "{scenario:?}");
            assert_eq!(stats.newer_status, newer_status, "{scenario:?}");
            assert_eq!((stats.lookups, stats.starts), (1, 6), "{scenario:?}");
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn a_newer_capture_restores_only_evicted_filters_that_still_cover_the_hud() {
        for (scenario, newer_status, lookups, starts, cached) in [
            (Scenario::RestoreAfterEviction, 0, 1, 6, 0b11),
            (Scenario::RestorePartialAfterEviction, 60, 1, 6, 0b01),
            (Scenario::SkipRestoreAfterHudChange, 0, 1, 6, 0b00),
            (Scenario::SkipRestoreAfterReplacement, 0, 2, 10, 0b01),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 60, "{scenario:?}");
            assert_eq!(stats.newer_status, newer_status, "{scenario:?}");
            assert_eq!(
                (stats.lookups, stats.starts),
                (lookups, starts),
                "{scenario:?}"
            );
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn late_callbacks_do_not_replace_newer_filter_outcomes() {
        assert!(unsafe { dd_test_filter_orders_uses_by_batch() });
    }

    #[test]
    fn a_middle_batch_cannot_restore_an_evicted_filter_after_a_newer_failure() {
        let (status, stats, requests) =
            fixture_capture([1, 2, 0], Scenario::SkipRestoreAfterNewerFailure);
        assert_eq!(status, 60);
        assert_eq!((stats.newer_status, stats.newest_status), (0, 42));
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (1, 8, 0b01)
        );
        assert!(requests.iter().all(|request| request.image.is_none()));
    }

    #[test]
    fn a_cold_capture_skips_cache_publication_after_the_hud_changes() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::SkipStalePublication);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (1, 2, 0)
        );
    }

    #[test]
    fn newly_visible_panel_requires_a_fresh_complete_filter() {
        let (status, stats, requests) = fixture_capture([1, 2, 0], Scenario::MissingPanel);
        assert_eq!(status, i64::MIN);
        assert_eq!((stats.lookups, stats.starts), (2, 2));
        assert!(requests.iter().all(|r| r.image.is_none()));
    }

    #[test]
    fn capture_fixture_rejects_incomplete_hud_exclusion_before_capturing() {
        for ids in [[1, u32::MAX, 0], [u32::MAX, 2, 0], [1, 2, u32::MAX]] {
            let (status, stats, requests) = fixture_capture(ids, Scenario::Success);
            assert_eq!(status, i64::MIN);
            assert_eq!((stats.lookups, stats.starts), (1, 0));
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn capture_fixture_discards_partial_batches() {
        const ETIMEDOUT: i64 = 60;
        for (scenario, result, counts, wait_timed_out) in [
            (Scenario::LateImage, (ETIMEDOUT, 0), (2, 1, 1), 1),
            (Scenario::AtDeadline, (ETIMEDOUT, 0), (2, 2, 0), 0),
            (Scenario::DisplayError, (42, 2), (2, 2, 0), 0),
            (Scenario::LateContent, (ETIMEDOUT, 0), (0, 0, 1), 1),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), result, "{scenario:?}");
            assert_eq!(
                (stats.starts, stats.completed, stats.late),
                counts,
                "{scenario:?}"
            );
            assert_eq!(stats.wait_timed_out, wait_timed_out, "{scenario:?}");
            assert_eq!(stats.lookups, 1);
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    #[ignore = "requires macOS 14+ and screen recording permission"]
    fn screen_capture_kit_consecutive_frames() {
        assert!(unsafe { dd_has_screenshots() });
        let displays = screens().unwrap();
        let bounds = displays[0].pixels;
        for _ in 0..8 {
            let started = std::time::Instant::now();
            let frame = capture(&displays, bounds).unwrap();
            assert_eq!(frame.dimensions(), (bounds.width, bounds.height));
            eprintln!("ScreenCaptureKit frame {:?}", started.elapsed());
        }
    }

    #[test]
    #[ignore = "requires macOS 14+, screen recording permission and a visible window"]
    fn screen_capture_kit_requires_complete_hud_exclusion() {
        assert!(unsafe { dd_has_screenshots() });
        let display = screens().unwrap()[0];
        let grab = |ids| screenshots(&mut [Screenshot::new(&display)], ids, 0);
        // Pick an ID that ScreenCaptureKit actually exposes. The Quartz
        // list can also include system windows that aren't shareable.
        let windows = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
            .unwrap()
            .get_all_values();
        let visible = windows
            .into_iter()
            .map(|id| id as usize as u32)
            .filter(|&id| id != 0)
            .find(|&id| grab([id, 0, 0]).is_ok())
            .expect("a shareable window");
        grab([0, visible, 0]).unwrap();
        for ids in [
            [visible, u32::MAX, 0],
            [u32::MAX, visible, 0],
            [u32::MAX, u32::MAX - 1, 0],
        ] {
            assert!(matches!(grab(ids), Err(DesktopError::Backend(msg))
                if msg.contains("incomplete HUD window exclusion")));
        }
    }

    // Opt in on a Mac with two active displays and screen recording permission.
    // No pixels leave this process.
    #[test]
    #[ignore = "requires macOS 14+, screen recording permission and two displays"]
    fn screen_capture_kit_multiple_displays() {
        assert!(unsafe { dd_has_screenshots() });
        let displays = screens().unwrap();
        assert!(displays.len() >= 2);
        let mapper =
            crate::desktop::CoordinateMapper::new(displays.iter().map(Screen::info).collect())
                .unwrap();
        let desktop = mapper.bounds(None).unwrap();
        let combined = capture(&displays, desktop).unwrap();
        assert_eq!(combined.dimensions(), (desktop.width, desktop.height));
        for display in &displays {
            let b = display.pixels;
            let single = capture(&displays, b).unwrap();
            assert_eq!(single.dimensions(), (b.width, b.height));
            let offset = (b.x.abs_diff(desktop.x), b.y.abs_diff(desktop.y));
            // A transparent region means this screen was skipped in composition.
            for (frame, (x, y)) in [(&single, (0, 0)), (&combined, offset)] {
                assert_ne!(frame.get_pixel(x + b.width / 2, y + b.height / 2)[3], 0);
            }
        }
    }

    #[test]
    fn backing_pixel_edges_survive_mixed_scales_and_negative_origins() {
        let display = |x: f64, y: f64, scale: f64| Screen {
            id: 0,
            primary: x == 0. && y == 0.,
            scale,
            points: CGRect::new(&CGPoint::new(x, y), &CGSize::new(1440., 900.)),
            pixels: Rect {
                x: 0,
                y: 0,
                width: (1440. * scale) as u32,
                height: (900. * scale) as u32,
            },
        };
        let mut screens = [
            display(-1440., 0., 2.),
            display(0., 0., 2.),
            display(1440., 0., 1.),
            display(0., -900., 1.),
        ];
        layout(&mut screens, true);
        layout(&mut screens, false);
        for screen in screens {
            let b = screen.pixels;
            let origin = screen.points.origin;
            assert_eq!(b.x, (origin.x * 2.) as i32);
            assert_eq!(b.y, origin.y as i32);
            let last = (b.x + b.width as i32 - 1, b.y + b.height as i32 - 1);
            assert_eq!(screen.to_pixels(screen.to_point(last.0, last.1)), last);
        }
    }
}
