#![cfg(target_os = "linux")]

#[cfg(feature = "wayland")]
use deskdive::desktop;
#[cfg(feature = "wayland")]
use futures::StreamExt;
use std::process::Command;
#[cfg(feature = "wayland")]
use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
};

#[path = "control_support.rs"]
pub mod support;
#[path = "fixtures/xvfb.rs"]
mod xvfb;

const XVFB_CHILD: &str = "DESKDIVE_NATIVE_LINUX_XVFB_CHILD";

// Re-exec only the named test on a server owned by xvfb-run. The child has
// neither the workstation's display credentials nor its session bus.
fn run_xvfb(test: &str, environment: &[(&str, &str)]) {
    let (_lock, mut command) = xvfb::command("98").unwrap();
    let home = tempfile::tempdir().unwrap();
    let result = command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", home.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env(XVFB_CHILD, test)
        .envs(environment.iter().copied())
        .args(["-s", "-screen 0 640x480x24 -nolisten tcp"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .status();
    if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        eprintln!("Skipping {test}: xvfb-run is unavailable");
        return;
    }
    assert!(result.unwrap().success(), "isolated Xvfb: {test}");
}

mod x11 {
    use super::{Command, XVFB_CHILD, run_xvfb};
    use deskdive::{
        control::{ActionPacing, HeldGroup, HeldKeys, Modifier, PauseCause, SessionState},
        desktop::{
            AppCoverage, CaptureRequest, CheckResult, DesktopBackend, DesktopError, InputEvent,
            InputKind, InputSource, InterventionSource, MouseButton, NormPoint, Observation,
            ObservationRef, Primitive, Rect, SurfaceEvidence, TargetBinding, X11Desktop,
            x11::XInputSources,
        },
    };
    use futures::{StreamExt, stream::BoxStream};
    use std::{error::Error, time::Duration};
    use tokio::time::{Instant, timeout};
    use tokio_util::sync::CancellationToken;
    use x11rb::{
        connection::{Connection, RequestConnection},
        protocol::{
            Event,
            randr::{self, ConnectionExt as _},
            xinput::{self, ConnectionExt as _},
            xkb::{self, ConnectionExt as _},
            xproto::{
                AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _,
                CreateWindowAux, EventMask, InputFocus, KeyButMask, MOTION_NOTIFY_EVENT, PropMode,
                Window, WindowClass,
            },
            xtest::ConnectionExt as _,
        },
        rust_connection::RustConnection,
        wrapper::ConnectionExt as _,
    };

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;
    type InputStream = BoxStream<'static, Result<InputEvent, DesktopError>>;

    const BOUNDS: Rect = Rect {
        x: 0,
        y: 0,
        width: 640,
        height: 480,
    };

    pub(super) struct Display {
        conn: RustConnection,
        root: Window,
        pub(super) desktop: X11Desktop,
    }

    impl Display {
        pub(super) fn new() -> TestResult<Self> {
            let (conn, screen) = x11rb::connect(None)?;
            conn.xinput_xi_query_version(2, 1)?.reply()?;
            let devices = conn.xinput_xi_query_device(xinput::Device::ALL)?.reply()?;
            assert!(devices.infos.iter().any(|d| d.name == b"Xvfb keyboard"));
            assert!(devices.infos.iter().any(|d| d.name == b"Xvfb mouse"));
            let root = conn.setup().roots[screen].root;
            Ok(Self {
                conn,
                root,
                desktop: X11Desktop::new()?,
            })
        }

        fn window(&self, parent: Window, x: i16, class: Option<&[u8]>) -> TestResult<Window> {
            let id = self.conn.generate_id()?;
            self.conn
                .create_window(
                    0,
                    id,
                    parent,
                    x,
                    20,
                    200,
                    140,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new().background_pixel(0x336699),
                )?
                .check()?;
            if let Some(class) = class {
                self.class(id, class)?;
            }
            self.conn.map_window(id)?.check()?;
            Ok(id)
        }

        fn class(&self, id: Window, class: &[u8]) -> TestResult {
            self.conn
                .change_property8(
                    PropMode::REPLACE,
                    id,
                    AtomEnum::WM_CLASS,
                    AtomEnum::STRING,
                    class,
                )?
                .check()?;
            Ok(())
        }

        pub(super) fn focus(&self, id: Window) -> TestResult {
            self.conn
                .set_input_focus(InputFocus::PARENT, id, x11rb::CURRENT_TIME)?
                .check()?;
            Ok(())
        }

        #[cfg(feature = "tray")]
        pub(super) fn editor(&self, x: i16, pid: u32) -> TestResult<Window> {
            let id = self.window(self.root, x, Some(b"fixture-instance\0NativeEditor\0"))?;
            let atom = self.conn.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
            self.conn
                .change_property32(PropMode::REPLACE, id, atom, AtomEnum::CARDINAL, &[pid])?
                .check()?;
            self.focus(id)?;
            Ok(id)
        }

        pub(super) async fn target(&self) -> TestResult<(Observation, TargetBinding)> {
            let app = self.window(self.root, 0, Some(b"editor\0Editor\0"))?;
            self.focus(app)?;
            let obs = self.desktop.observe(Default::default()).await?;
            let foreground = self.desktop.window_identity(&obs).unwrap();
            assert_eq!(foreground.id, app.to_string());
            let binding = self.desktop.binding().reference;
            let target = TargetBinding {
                observation: ObservationRef {
                    surface_id: binding.surface_id,
                    observation_id: obs.observation_id.try_into()?,
                },
                evidence: SurfaceEvidence {
                    binding,
                    topology_revision: 1,
                    layout_revision: 1,
                    source_revision: self.desktop.source_revision(obs.observation_id),
                    geometry: self.desktop.window_geometry(obs.observation_id),
                    foreground: Some(foreground),
                    hit: None,
                },
                anchor: None,
            };
            assert_eq!(self.desktop.preflight(&target).await, CheckResult::Matched);
            Ok((obs, target))
        }

        pub(super) fn keymap(&self) -> [u8; 32] {
            self.conn.query_keymap().unwrap().reply().unwrap().keys
        }

        pub(super) fn pointer_mask(&self) -> KeyButMask {
            self.conn
                .query_pointer(self.root)
                .unwrap()
                .reply()
                .unwrap()
                .mask
        }

        fn keycode(&self, symbol: u32) -> TestResult<u8> {
            let first = self.conn.setup().min_keycode;
            let count = self.conn.setup().max_keycode - first + 1;
            let map = self.conn.get_keyboard_mapping(first, count)?.reply()?;
            let index = map
                .keysyms
                .chunks_exact(usize::from(map.keysyms_per_keycode))
                .position(|row| row[0] == symbol)
                .expect("mapped keysym");
            Ok(first + u8::try_from(index)?)
        }

        fn swap_keycodes(&self, first: u8, second: u8) -> TestResult {
            let a = self.conn.get_keyboard_mapping(first, 1)?.reply()?;
            let b = self.conn.get_keyboard_mapping(second, 1)?.reply()?;
            assert_eq!(a.keysyms_per_keycode, b.keysyms_per_keycode);
            self.conn
                .change_keyboard_mapping(1, first, b.keysyms_per_keycode, &b.keysyms)?
                .check()?;
            self.conn
                .change_keyboard_mapping(1, second, a.keysyms_per_keycode, &a.keysyms)?
                .check()?;
            Ok(())
        }

        fn watch_releases(&self, target: &TargetBinding) -> TestResult {
            let window = target.evidence.foreground.as_ref().unwrap().id.parse()?;
            self.conn
                .change_window_attributes(
                    window,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_RELEASE),
                )?
                .check()?;
            Ok(())
        }

        // Call after the independent keymap round trip. An empty ledger alone
        // cannot tell us which key-up the focused application received.
        fn releases(&self) -> TestResult<Vec<u8>> {
            let mut codes = Vec::new();
            while let Some(event) = self.conn.poll_for_event()? {
                if let Event::KeyRelease(up) = event {
                    codes.push(up.detail);
                }
            }
            Ok(codes)
        }

        async fn xtest_motion(&self, events: &mut InputStream, dx: i16) -> TestResult<u32> {
            self.conn
                .xtest_fake_input(MOTION_NOTIFY_EVENT, 1, 0, self.root, dx, 0, 0)?
                .check()?;
            let event = timeout(Duration::from_secs(1), events.next())
                .await?
                .unwrap()?;
            assert_eq!(event.source, InputSource::Synthetic);
            assert!(!event.source.may_interrupt(true));
            assert_eq!(
                event.kind,
                InputKind::Motion {
                    dx: f64::from(dx),
                    dy: 0.
                }
            );
            Ok(event.server_time_ms.unwrap())
        }

        fn split_monitors(&self) -> TestResult {
            let outputs = self
                .conn
                .randr_get_screen_resources_current(self.root)?
                .reply()?
                .outputs;
            assert_eq!(outputs.len(), 1);
            for (name, x, outputs) in [
                (b"LEFT".as_slice(), 0, outputs),
                (b"RIGHT".as_slice(), 320, Vec::new()),
            ] {
                let name = self.conn.intern_atom(false, name)?.reply()?.atom;
                self.conn
                    .randr_set_monitor(
                        self.root,
                        randr::MonitorInfo {
                            name,
                            primary: x == 0,
                            automatic: false,
                            x,
                            y: 0,
                            width: 320,
                            height: 480,
                            width_in_millimeters: 85,
                            height_in_millimeters: 127,
                            outputs,
                        },
                    )?
                    .check()?;
            }
            Ok(())
        }

        // t2 is the readback of the last released input. The independent X11
        // connection checks the server's state as well as the backend's ledger.
        fn assert_relinquished(&self, trigger: &str, t0: Instant) {
            let keys = self.keymap();
            let buttons = self.pointer_mask();
            let t2 = Instant::now();
            assert_eq!(keys, [0; 32]);
            assert!(
                !buttons
                    .intersects(KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3)
            );
            assert!(self.desktop.held_inputs().unwrap().clear());
            let capability = self.desktop.capabilities().intervention.unwrap();
            assert_eq!(capability.source, InterventionSource::XInput2);
            let elapsed = t2 - t0;
            eprintln!(
                "Xvfb {trigger}: t2 - t0 = {elapsed:?}, bound = {:?}",
                capability.relinquishment_bound
            );
            assert!(elapsed <= capability.relinquishment_bound);
        }
    }

    fn held_keys(key: &str, modifier: Option<Modifier>) -> HeldGroup {
        HeldGroup::Keys {
            keys: HeldKeys::One([key.into()]),
            modifier,
        }
    }

    fn down(keys: &[u8; 32], code: u8) -> bool {
        keys[usize::from(code / 8)] & (1 << (code % 8)) != 0
    }

    async fn key_edge(events: &mut InputStream, key: &str, pressed: bool) -> TestResult {
        let event = timeout(Duration::from_secs(2), events.next())
            .await?
            .unwrap()?;
        assert_eq!(event.source, InputSource::Synthetic);
        assert_eq!(
            event.kind,
            InputKind::Key {
                key: key.into(),
                pressed
            }
        );
        assert_eq!(event.f8_edge(true), None);
        Ok(())
    }

    #[tokio::test]
    async fn hold_releases_press_time_keycodes_after_xkb_group_switch() -> TestResult {
        let test = "x11::hold_releases_press_time_keycodes_after_xkb_group_switch";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        assert!(
            Command::new("setxkbmap")
                .args(["-layout", "us,de"])
                .status()?
                .success()
        );
        let (_, target) = display.target().await?;
        let d = &display.desktop;
        display.watch_releases(&target)?;
        let ctrl = display.keycode(0xffe3)?;
        let y = display.keycode(u32::from(b'y'))?;
        let z = display.keycode(u32::from(b'z'))?;
        let initial = display.keymap();
        assert_eq!(initial, [0; 32]);
        assert!(d.supports_hold());
        let group = held_keys("y", Some(Modifier::Control));
        d.press_group(group.clone(), target.clone(), CancellationToken::new())
            .await?;
        let us = display.keymap();
        assert!(down(&us, ctrl) && down(&us, y));
        assert!(display.pointer_mask().contains(KeyButMask::CONTROL));
        assert_eq!(us.iter().map(|b| b.count_ones()).sum::<u32>(), 2);
        let c = &display.conn;
        assert!(c.xkb_use_extension(1, 0)?.reply()?.supported);
        c.send_trait_request_without_reply(xkb::LatchLockStateRequest {
            device_spec: xkb::ID::USE_CORE_KBD.into(),
            lock_group: true,
            group_lock: xkb::Group::M2,
            ..Default::default()
        })?
        .check()?;
        assert_eq!(
            c.xkb_get_state(xkb::ID::USE_CORE_KBD.into())?
                .reply()?
                .group,
            xkb::Group::M2
        );
        assert_eq!(display.keymap(), us);
        // Explicit release uses the old codes even if the monitor has not
        // processed the layout notification yet.
        let t0 = Instant::now();
        d.clone().release_all_inputs().await?;
        display.assert_relinquished("release after layout switch", t0);
        assert_eq!(display.releases()?, [y, ctrl]);
        d.press_group(group, target, CancellationToken::new())
            .await?;
        let de = display.keymap();
        assert!(down(&de, ctrl) && down(&de, z));
        assert_ne!(de, us, "Y must resolve to a different press-time keycode");
        assert_eq!(de.iter().map(|b| b.count_ones()).sum::<u32>(), 2);
        assert_eq!(
            us.iter()
                .zip(de)
                .map(|(a, b)| (a & b).count_ones())
                .sum::<u32>(),
            1
        );
        d.release_all_inputs().await?;
        assert_eq!(display.keymap(), initial);
        assert_eq!(display.releases()?, [z, ctrl]);
        assert!(d.held_inputs().unwrap().clear());
        Ok(())
    }

    #[tokio::test]
    async fn remapped_held_key_releases_only_its_original_code() -> TestResult {
        let test = "x11::remapped_held_key_releases_only_its_original_code";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        let (_, target) = display.target().await?;
        display.watch_releases(&target)?;
        let (a, b) = (
            display.keycode(u32::from(b'a'))?,
            display.keycode(u32::from(b'b'))?,
        );
        let d = &display.desktop;
        // No subscription here. The release must work even before MappingNotify.
        d.press_group(held_keys("a", None), target, CancellationToken::new())
            .await?;
        assert!(down(&display.keymap(), a));
        display.swap_keycodes(a, b)?;
        assert_eq!(display.keycode(u32::from(b'a'))?, b);
        let held = display.keymap();
        assert!(down(&held, a) && !down(&held, b));
        let t0 = Instant::now();
        d.release_all_inputs().await?;
        display.assert_relinquished("remapped held key", t0);
        assert_eq!(display.releases()?, [a]);
        Ok(())
    }

    #[tokio::test]
    async fn destroyed_drag_target_settles_and_invalidates_the_pin() -> TestResult {
        let test = "x11::destroyed_drag_target_settles_and_invalidates_the_pin";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        let (obs, target) = display.target().await?;
        let id = target.evidence.foreground.as_ref().unwrap().id.parse()?;
        let d = &display.desktop;
        let mut events = d.events();
        let mut drag = d.apply(
            obs.observation_id,
            Primitive::Drag {
                from: NormPoint::from_pixel(obs.bounds, 40, 50)?,
                to: NormPoint::from_pixel(obs.bounds, 600, 420)?,
                button: MouseButton::Left,
            },
            CancellationToken::new(),
        );
        timeout(Duration::from_secs(3), async {
            loop {
                tokio::select! {
                    result = &mut drag => panic!("drag finished before destruction: {result:?}"),
                    event = events.next() => {
                        let event = event.unwrap().unwrap();
                        assert_eq!(event.source, InputSource::Synthetic);
                        if matches!(event.kind, InputKind::Button { button: MouseButton::Left, pressed: true, .. }) {
                            break;
                        }
                    }
                }
            }
        }).await?;
        let p = display.conn.query_pointer(display.root)?.reply()?;
        assert_eq!(p.child, id);
        assert!(p.mask.contains(KeyButMask::BUTTON1));
        display.conn.destroy_window(id)?.check()?;
        // No cancellation or manual cleanup to mask a missed button-up.
        timeout(Duration::from_secs(3), drag).await??;
        assert!(!display.pointer_mask().contains(KeyButMask::BUTTON1));
        assert!(d.held_inputs().unwrap().clear());
        assert_eq!(d.preflight(&target).await, CheckResult::Changed);
        display.target().await?;
        Ok(())
    }

    #[tokio::test]
    async fn randr_resize_rejects_stale_geometry_and_recaptures() -> TestResult {
        let test = "x11::randr_resize_rejects_stale_geometry_and_recaptures";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        let (before, target) = display.target().await?;
        assert_eq!(before.bounds, BOUNDS);
        // Xvfb typically advertises just one mode. Add a smaller one on this
        // disposable server so the same connected output changes geometry.
        for args in [
            &[
                "--newmode",
                "DD480x320",
                "12",
                "480",
                "488",
                "520",
                "576",
                "320",
                "323",
                "327",
                "343",
            ][..],
            &["--addmode", "screen", "DD480x320"],
            &["--output", "screen", "--mode", "DD480x320"],
        ] {
            let output = match Command::new("xrandr").args(args).output() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    eprintln!("SKIP {test}: xrandr unavailable: {e}");
                    return Ok(());
                }
                result => result?,
            };
            if !output.status.success() {
                eprintln!(
                    "SKIP {test}: Xvfb rejected xrandr {args:?} ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
                return Ok(());
            }
        }
        let root = display.conn.get_geometry(display.root)?.reply()?;
        assert_eq!((root.width, root.height), (480, 320));
        assert_eq!(
            display.desktop.preflight(&target).await,
            CheckResult::Changed
        );
        let after = display.desktop.observe(Default::default()).await?;
        assert_eq!(
            display.desktop.window_identity(&after),
            target.evidence.foreground
        );
        assert_eq!(after.frame.dimensions(), (480, 320));
        assert_eq!(
            after.bounds,
            Rect {
                width: 480,
                height: 320,
                ..BOUNDS
            }
        );
        assert_eq!(after.monitors[0].bounds, after.bounds);
        assert!(after.observation_id > before.observation_id);
        Ok(())
    }

    #[tokio::test]
    async fn xtest_1000_hz_motion_burst_stays_synthetic() -> TestResult {
        let test = "x11::xtest_1000_hz_motion_burst_stays_synthetic";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        let mut events = display.desktop.events();
        let start = Instant::now();
        let mut first = None;
        let mut span = 0;
        for tick in 0..1000 {
            tokio::time::sleep_until(start + Duration::from_millis(tick)).await;
            let dx = if tick % 2 == 0 { 1 } else { -1 };
            let ms = display.xtest_motion(&mut events, dx).await?;
            span = ms.wrapping_sub(*first.get_or_insert(ms));
        }
        eprintln!("XTEST 1000 relative motions, target 1 kHz, XI2 span {span} ms");
        assert!((900..=2000).contains(&span));
        assert!(display.desktop.held_inputs().unwrap().clear());
        Ok(())
    }

    #[tokio::test]
    async fn xi2_slow_motion_uses_server_cadence_across_clock_wrap() -> TestResult {
        let test = "x11::xi2_slow_motion_uses_server_cadence_across_clock_wrap";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        let devices = display
            .conn
            .xinput_xi_query_device(xinput::Device::ALL)?
            .reply()?;
        let sources = XInputSources::from_devices(&devices.infos);
        let mouse = devices
            .infos
            .iter()
            .find(|d| d.name == b"Xvfb mouse")
            .unwrap();
        assert!(sources.physical_pointer(mouse.deviceid));
        // #259b. Measure the server's actual intervals, then simulate a
        // separate physical slave at one receipt time across a clock wrap.
        // XTEST itself never supplies physical takeover evidence.
        let mut events = display.desktop.events();
        for hz in [45, 50, 55, 89] {
            let start = Instant::now();
            let mut times = [0_u32; 7];
            for (i, ms) in times.iter_mut().enumerate() {
                tokio::time::sleep_until(start + Duration::from_micros(i as u64 * 1_000_000 / hz))
                    .await;
                *ms = display.xtest_motion(&mut events, 1).await?;
            }
            let span = times[6].wrapping_sub(times[0]);
            eprintln!("XTEST {hz} units/s, six XI2 intervals in {span} ms");
            assert!((51..250).contains(&span));
            let io = std::sync::Arc::new(crate::support::Harness::default());
            let owner = io.start().await;
            owner.command("watch".into()).await?;
            let at = Instant::now();
            let sample = |ms, dx| {
                io.input.push(InputEvent {
                    source: sources.classify(mouse.deviceid),
                    at,
                    server_time_ms: Some(ms),
                    kind: InputKind::Motion { dx, dy: 0. },
                })
            };
            sample(u32::MAX - 400, 6.);
            for (i, ms) in times.iter().enumerate() {
                sample((u32::MAX - 50).wrapping_add(ms.wrapping_sub(times[0])), 1.);
                let status = owner.status().await?;
                if i < 6 {
                    assert_eq!(status.state, SessionState::Running, "{hz} units/s");
                } else {
                    assert_eq!(status.pause_cause, Some(PauseCause::PhysicalTakeover));
                }
            }
            owner.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn native_f8_and_keymap_change_release_without_synthetic_pointing() -> TestResult {
        let test = "x11::native_f8_and_keymap_change_release_without_synthetic_pointing";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        let (_, target) = display.target().await?;
        let d = &display.desktop;
        let (f8, escape) = (display.keycode(0xffc5)?, display.keycode(0xff1b)?);
        assert_ne!(f8, escape);
        let mut events = d.events();
        // Xvfb delivers real XI2 raw events from XTEST. They must retain their
        // synthetic provenance, including F8 down/up across a keymap change.
        for (key, code, reported) in [
            ("F8", f8, "Key"),
            ("F8", escape, "Key"),
            ("Escape", f8, "Escape"),
        ] {
            d.press_group(
                held_keys(key, None),
                target.clone(),
                CancellationToken::new(),
            )
            .await?;
            assert!(down(&display.keymap(), code));
            key_edge(&mut events, reported, true).await?;
            d.release_all_inputs().await?;
            key_edge(&mut events, reported, false).await?;
            assert_eq!(display.keymap(), [0; 32]);
            if code == f8 && key == "F8" {
                d.press_group(
                    held_keys("y", Some(Modifier::Control)),
                    target.clone(),
                    CancellationToken::new(),
                )
                .await?;
                for _ in 0..2 {
                    key_edge(&mut events, "Key", true).await?;
                }
                assert!(display.pointer_mask().contains(KeyButMask::CONTROL));
                let t0 = Instant::now();
                display.swap_keycodes(f8, escape)?;
                for _ in 0..2 {
                    key_edge(&mut events, "Key", false).await?;
                }
                display.assert_relinquished("keymap invalidation", t0);
                assert_eq!(display.keycode(0xffc5)?, escape);
                assert_eq!(display.keycode(0xff1b)?, f8);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn app_exclusion_checks_the_native_source_and_suppresses_metadata() -> TestResult {
        let test = "x11::app_exclusion_checks_the_native_source_and_suppresses_metadata";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        let c = &display.conn;
        let d = &display.desktop;
        display.split_monitors()?;
        let public = display.window(display.root, 0, Some(b"editor\0Editor\0"))?;
        let frame = display.window(display.root, 360, None)?;
        let private = display.window(frame, 0, Some(b"notes\0PRIVATE\0"))?;
        let list = c.intern_atom(false, b"_NET_CLIENT_LIST")?.reply()?.atom;
        c.change_property32(
            PropMode::REPLACE,
            display.root,
            list,
            AtomEnum::WINDOW,
            &[public, private],
        )?
        .check()?;
        c.change_property8(
            PropMode::REPLACE,
            public,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Private",
        )?
        .check()?;
        c.change_property8(
            PropMode::REPLACE,
            private,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"excluded title",
        )?
        .check()?;
        let apps = [" private ".into()];
        let left = Rect {
            width: 320,
            ..BOUNDS
        };
        let right = Rect { x: 320, ..left };
        assert_eq!(d.app_coverage(BOUNDS, &[]), AppCoverage::Covered);
        assert_eq!(d.app_coverage(left, &apps), AppCoverage::Covered);
        assert_eq!(d.app_coverage(right, &apps), AppCoverage::Excluded);
        d.configure_exclusions(&apps)?;
        let capture_left = CaptureRequest {
            monitor_id: Some("LEFT".into()),
            max_size: None,
        };
        display.focus(private)?;
        let clear = d.observe(capture_left.clone()).await?;
        assert_eq!(clear.bounds, left);
        assert!(clear.active_window.is_none() && d.window_identity(&clear).is_none());
        assert!(
            d.observe_passive(capture_left.clone())
                .await?
                .active_window
                .is_none()
        );
        display.class(private, b"truncated")?;
        assert_eq!(d.app_coverage(left, &apps), AppCoverage::Covered);
        let unidentified = d.observe(capture_left.clone()).await?;
        assert_eq!(unidentified.observation_id, clear.observation_id + 1);
        assert!(unidentified.active_window.is_none() && d.window_identity(&unidentified).is_none());
        display.class(private, b"notes\0PRIVATE\0")?;
        display.focus(public)?;
        let full = CaptureRequest {
            monitor_id: None,
            max_size: Some((32, 24)),
        };
        for request in [
            full,
            CaptureRequest {
                monitor_id: Some("RIGHT".into()),
                max_size: None,
            },
        ] {
            assert_eq!(d.app_coverage(BOUNDS, &apps), AppCoverage::Excluded);
            assert!(matches!(
                d.observe(request.clone()).await,
                Err(DesktopError::Unavailable(_))
            ));
            assert!(matches!(
                d.observe_passive(request).await,
                Err(DesktopError::Unavailable(_))
            ));
        }
        let next = d.observe(capture_left.clone()).await?;
        assert_eq!(next.observation_id, unidentified.observation_id + 1);
        assert_eq!(next.active_window.unwrap().title, "Private");

        c.configure_window(frame, &ConfigureWindowAux::new().x(100))?
            .check()?;
        assert_eq!(d.check_app_exclusion(left, &apps), CheckResult::Changed);
        // Missing, malformed, or stale enumeration cannot establish coverage
        // for reparented clients. A clear title or an empty title is irrelevant.
        c.delete_property(display.root, list)?.check()?;
        assert_eq!(d.app_coverage(left, &apps), AppCoverage::Uncertain);
        c.change_property8(
            PropMode::REPLACE,
            display.root,
            list,
            AtomEnum::STRING,
            b"invalid",
        )?
        .check()?;
        assert_eq!(d.app_coverage(left, &apps), AppCoverage::Uncertain);
        let stale = display.window(display.root, 0, Some(b"gone\0Gone\0"))?;
        c.destroy_window(stale)?.check()?;
        c.change_property32(
            PropMode::REPLACE,
            display.root,
            list,
            AtomEnum::WINDOW,
            &[public, private, stale],
        )?
        .check()?;
        assert_eq!(d.app_coverage(left, &apps), AppCoverage::Uncertain);
        c.change_property32(
            PropMode::REPLACE,
            display.root,
            list,
            AtomEnum::WINDOW,
            &[public, private],
        )?
        .check()?;
        display.class(private, b"truncated")?;
        assert_eq!(d.check_app_exclusion(left, &apps), CheckResult::Unavailable);
        assert!(matches!(
            d.observe(capture_left.clone()).await,
            Err(DesktopError::Unavailable(_))
        ));
        c.unmap_window(frame)?.check()?;
        // Unmanaged root windows also need an identity, even without a title.
        let popup = display.window(display.root, 100, None)?;
        assert_eq!(d.app_coverage(left, &apps), AppCoverage::Uncertain);
        assert!(matches!(
            d.observe_passive(capture_left.clone()).await,
            Err(DesktopError::Unavailable(_))
        ));
        display.class(popup, b"menu\0Private\0")?;
        assert_eq!(d.app_coverage(left, &apps), AppCoverage::Excluded);
        c.unmap_window(popup)?.check()?;
        assert_eq!(d.app_coverage(left, &apps), AppCoverage::Covered);
        assert_eq!(
            d.observe(capture_left).await?.observation_id,
            next.observation_id + 1
        );
        Ok(())
    }

    #[tokio::test]
    async fn relinquishment_during_drag_and_calm_wait_is_bounded() -> TestResult {
        let test = "x11::relinquishment_during_drag_and_calm_wait_is_bounded";
        if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
            run_xvfb(test, &[]);
            return Ok(());
        }
        let display = Display::new()?;
        let (obs, target) = display.target().await?;
        let d = &display.desktop;
        let mut events = d.events();
        // Xvfb can initialize its XKB device map on the first synthetic key.
        // Process that notification with no retained input before measuring
        // a drag on the stable layout.
        d.apply(
            obs.observation_id,
            Primitive::Key {
                chord: vec!["F8".into()],
            },
            CancellationToken::new(),
        )
        .await?;
        key_edge(&mut events, "Key", true).await?;
        key_edge(&mut events, "Key", false).await?;
        let point = |x, y| NormPoint::from_pixel(obs.bounds, x, y).unwrap();
        // Use cancellation and priority release as controlled t0 triggers.
        // XTEST cannot supply a physical takeover or a hardware timing proof.
        for priority_release in [false, true] {
            d.press_group(
                held_keys("y", Some(Modifier::Control)),
                target.clone(),
                CancellationToken::new(),
            )
            .await?;
            let cancel = CancellationToken::new();
            let mut action = d.apply(
                obs.observation_id,
                Primitive::Drag {
                    from: point(30, 40),
                    to: point(600, 420),
                    button: MouseButton::Left,
                },
                cancel.clone(),
            );
            tokio::select! {
                result = &mut action => panic!("drag ended before interruption: {result:?}"),
                result = timeout(Duration::from_secs(3), async {
                    loop {
                        let event = events.next().await.unwrap().unwrap();
                        assert_eq!(event.source, InputSource::Synthetic);
                        if matches!(event.kind, InputKind::Button { pressed: true, button: MouseButton::Left, .. }) { break; }
                    }
                }) => result?,
            }
            assert!(
                display
                    .pointer_mask()
                    .contains(KeyButMask::BUTTON1 | KeyButMask::CONTROL)
            );
            let t0 = Instant::now();
            if priority_release {
                d.clone().release_all_inputs().await?;
            } else {
                cancel.cancel();
            }
            assert!(matches!(action.await, Err(DesktopError::Cancelled)));
            display.assert_relinquished(
                if priority_release {
                    "priority release during drag"
                } else {
                    "cancel during drag"
                },
                t0,
            );
        }
        d.press_group(
            held_keys("y", Some(Modifier::Control)),
            target,
            CancellationToken::new(),
        )
        .await?;
        let cancel = CancellationToken::new();
        let pointer = d
            .observe_passive(Default::default())
            .await?
            .pointer
            .unwrap()
            .point;
        let mut action = d.apply_paced(
            obs.observation_id,
            Primitive::Click {
                point: pointer,
                button: MouseButton::Left,
                count: 1,
            },
            ActionPacing::Calm,
            cancel.clone(),
        );
        tokio::select! {
            result = &mut action => panic!("Calm click ended before dwell interruption: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(30)) => {},
        }
        assert!(!display.pointer_mask().contains(KeyButMask::BUTTON1));
        assert!(display.pointer_mask().contains(KeyButMask::CONTROL));
        let t0 = Instant::now();
        cancel.cancel();
        assert!(matches!(action.await, Err(DesktopError::Cancelled)));
        display.assert_relinquished("cancel during Calm dwell", t0);
        Ok(())
    }
}

mod atspi {
    use super::Command;
    use deskdive::desktop::semantic;
    use tokio::time::Instant;

    #[test]
    fn absent_or_invalid_bus_is_unavailable() {
        const TEST: &str = "atspi::absent_or_invalid_bus_is_unavailable";
        const CHILD: &str = "DESKDIVE_NATIVE_LINUX_ATSPI_UNAVAILABLE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(semantic::platform(Instant::now()).is_none());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let missing = format!("unix:path={}/missing", dir.path().display());
        let regular = dir.path().join("regular-file");
        std::fs::write(&regular, "fixture").unwrap();
        let regular = format!("unix:path={}", regular.display());
        for address in [
            None,
            Some(missing.as_str()),
            Some(regular.as_str()),
            Some("invalid"),
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .env_clear()
                .env("HOME", dir.path())
                .env(CHILD, "1")
                .env("DBUS_SESSION_BUS_ADDRESS", &missing)
                .args(["--exact", TEST, "--nocapture"]);
            if let Some(address) = address {
                child.env("AT_SPI_BUS_ADDRESS", address);
            }
            assert!(
                child.status().unwrap().success(),
                "AT-SPI address {address:?}"
            );
        }
    }

    #[cfg(not(any(feature = "tray", feature = "wayland")))]
    #[tokio::test]
    async fn no_dbus_features_disable_the_semantic_provider() {
        use deskdive::desktop::{DesktopBackend, TextEntryEvidence};
        assert!(semantic::platform(Instant::now()).is_none());
        let test = "atspi::no_dbus_features_disable_the_semantic_provider";
        if std::env::var(super::XVFB_CHILD).as_deref() != Ok(test) {
            super::run_xvfb(test, &[]);
            return;
        }
        let display = super::x11::Display::new().unwrap();
        assert_eq!(
            display.desktop.text_entry_evidence().await.unwrap(),
            TextEntryEvidence::Unavailable
        );
    }

    // The service implementation is available with tray (zbus/service).
    // All names/content below belong to the private fixture.
    #[cfg(feature = "tray")]
    mod bus {
        use super::*;
        use deskdive::{
            desktop::{
                DesktopBackend, DesktopError, EntryReason, EntrySource, EntryState,
                TextEntryEvidence,
                semantic::{SemanticProvider, SnapshotLimits},
            },
            subprocess::STATELESS_TIMEOUT,
            surface::{SurfaceBinding, SurfaceBindingRef, SurfaceKind},
        };
        use std::{
            collections::HashMap,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
            },
        };
        use zbus::{Connection, OwnedObjectPath, connection::Builder};

        const ROOT: &str = "/org/a11y/atspi/accessible/root";
        const CHILD: &str = "DESKDIVE_NATIVE_LINUX_ATSPI_BUS_CHILD";
        const BINDING: SurfaceBinding = SurfaceBinding {
            reference: SurfaceBindingRef {
                surface_id: 9,
                binding_generation: 2,
            },
            kind: SurfaceKind::Native,
        };
        const LIMITS: SnapshotLimits = SnapshotLimits {
            nodes: 16,
            depth: 4,
            string_bytes: 256,
            timeout: STATELESS_TIMEOUT,
        };
        const CONTROLS: [&str; 4] = ["/password", "/masked", "/editable", "/label"];

        fn run_private_bus(test: &str) {
            let dir = tempfile::tempdir().unwrap();
            // A session bus with no service activation directories. Probing a
            // missing registry cannot start the workstation's accessibility bus.
            let config = dir.path().join("bus.conf");
            std::fs::write(
                &config,
                format!(
                    r#"<busconfig>
                <type>session</type><listen>unix:tmpdir={}</listen><auth>EXTERNAL</auth>
                <policy context="default">
                    <allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>
                </policy>
            </busconfig>"#,
                    dir.path().display()
                ),
            )
            .unwrap();
            let result = Command::new("dbus-run-session")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", dir.path())
                .env(CHILD, test)
                .arg(format!("--config-file={}", config.display()))
                .arg("--")
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture", "--test-threads=1"])
                .status();
            if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                eprintln!("Skipping {test}: dbus-run-session is unavailable");
                return;
            }
            assert!(result.unwrap().success(), "private AT-SPI bus: {test}");
        }

        #[derive(Default)]
        struct State {
            focus: AtomicUsize,
            switch_focus: std::sync::Mutex<Option<(Arc<crate::x11::Display>, u32)>>,
            stall_extents: AtomicBool,
            stalled_calls: AtomicUsize,
            unidentified: AtomicBool,
            app_reads: AtomicUsize,
            window_reads: AtomicUsize,
            forbidden_reads: AtomicUsize,
        }

        struct BusAddress(String);

        #[zbus::interface(name = "org.a11y.Bus")]
        impl BusAddress {
            fn get_address(&self) -> &str {
                &self.0
            }
        }

        struct Accessible(&'static str, Arc<State>);

        impl Accessible {
            fn children(&self) -> &'static [&'static str] {
                match self.0 {
                    ROOT => &["/app"],
                    "/app" => &["/window"],
                    "/window" => &CONTROLS,
                    "/password" | "/masked" => {
                        self.1.forbidden_reads.fetch_add(1, Relaxed);
                        &["/secret"]
                    }
                    _ => &[],
                }
            }
        }

        #[zbus::interface(name = "org.a11y.atspi.Accessible")]
        impl Accessible {
            #[zbus(property)]
            fn child_count(&self) -> i32 {
                self.children().len() as i32
            }

            fn get_child_at_index(&self, index: i32) -> ((String, OwnedObjectPath),) {
                ((
                    "org.example.NativeLinuxFixture".into(),
                    self.children()[index as usize].try_into().unwrap(),
                ),)
            }

            #[zbus(property)]
            fn name(&self) -> &str {
                match self.0 {
                    "/app" => {
                        self.1.app_reads.fetch_add(1, Relaxed);
                        if self.1.unidentified.load(Relaxed) {
                            " "
                        } else {
                            "Fixture Editor"
                        }
                    }
                    "/window" => {
                        self.1.window_reads.fetch_add(1, Relaxed);
                        "Fixture window"
                    }
                    "/label" => "Done",
                    _ => {
                        self.1.forbidden_reads.fetch_add(1, Relaxed);
                        "fixture-secret"
                    }
                }
            }

            fn get_state(&self) -> Vec<u32> {
                if self.0 == "/secret" {
                    self.1.forbidden_reads.fetch_add(1, Relaxed);
                }
                let flags = match self.0 {
                    "/window" => 1 << 1,                // ACTIVE
                    "/editable" => (1 << 7) | (1 << 8), // EDITABLE | ENABLED
                    _ => 0,
                };
                let focused = CONTROLS.get(self.1.focus.load(Relaxed)) == Some(&self.0);
                vec![flags | if focused { 1 << 12 } else { 0 }, 0]
            }

            fn get_role(&self) -> u32 {
                match self.0 {
                    "/window" => 23,   // FRAME
                    "/password" => 40, // PASSWORD_TEXT
                    "/label" => 29,    // LABEL
                    _ => 79,           // ENTRY
                }
            }

            fn get_role_name(&self) -> &str {
                match self.0 {
                    "/window" => "frame",
                    "/password" => "password text",
                    "/label" => "label",
                    _ => "entry",
                }
            }

            fn get_attributes(&self) -> HashMap<&str, &str> {
                if self.0 == "/editable"
                    && let Some((display, xid)) = self.1.switch_focus.lock().unwrap().take()
                {
                    display.focus(xid).unwrap();
                }
                if self.0 == "/masked" {
                    HashMap::from([("text-input-type", "password")])
                } else {
                    HashMap::new()
                }
            }
        }

        struct Component(Arc<State>);

        #[zbus::interface(name = "org.a11y.atspi.Component")]
        impl Component {
            async fn get_extents(&self, _coordinate_type: u32) -> ((i32, i32, i32, i32),) {
                if self.0.stall_extents.load(Relaxed) {
                    self.0.stalled_calls.fetch_add(1, Relaxed);
                    std::future::pending::<()>().await;
                }
                ((0, 20, 200, 140),)
            }
        }

        struct EditableText(Arc<State>);

        #[zbus::interface(name = "org.a11y.atspi.Text")]
        impl EditableText {
            fn get_text(&self, _start_offset: i32, _end_offset: i32) -> &str {
                self.0.forbidden_reads.fetch_add(1, Relaxed);
                "fixture-secret"
            }
        }

        async fn fixture() -> (Connection, Arc<State>) {
            let state = Arc::new(State::default());
            let mut service = Builder::session()
                .name("org.a11y.Bus")
                .name("org.a11y.atspi.Registry")
                .name("org.example.NativeLinuxFixture")
                .serve_at("/window", Component(state.clone()))
                .serve_at(
                    "/org/a11y/bus",
                    BusAddress(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap()),
                );
            for path in [ROOT, "/app", "/window", "/secret"]
                .into_iter()
                .chain(CONTROLS)
            {
                service = service.serve_at(path, Accessible(path, state.clone()));
                if CONTROLS.contains(&path) || path == "/secret" {
                    service = service.serve_at(path, EditableText(state.clone()));
                }
            }
            (service.build().await.unwrap(), state)
        }

        fn x11_child(test: &str) -> bool {
            if std::env::var(CHILD).as_deref() != Ok(test) {
                run_private_bus(test);
            } else if std::env::var(crate::XVFB_CHILD).as_deref() != Ok(test) {
                let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
                crate::run_xvfb(
                    test,
                    &[(CHILD, test), ("DBUS_SESSION_BUS_ADDRESS", &address)],
                );
            } else {
                return true;
            }
            false
        }

        #[tokio::test]
        async fn x11_protection_follows_the_live_window_across_a_cached_observation() {
            use deskdive::{
                control::{
                    Action, ControlConfig, Envelope, ExecutionMode, ResultMsg, Update,
                    start_control,
                },
                models::routing::build_models,
                overlay::FakeOverlay,
            };
            if !x11_child(
                "atspi::bus::x11_protection_follows_the_live_window_across_a_cached_observation",
            ) {
                return;
            }
            let (_bus, state) = fixture().await;
            let display = crate::x11::Display::new().unwrap();
            let first = display.editor(0, std::process::id()).unwrap();
            let owner = start_control(
                ControlConfig {
                    execution_mode: ExecutionMode::StepConfirm,
                    ..Default::default()
                },
                Arc::new(display.desktop.clone()),
                Arc::new(FakeOverlay::new()),
                None,
                build_models(&Default::default()).unwrap(),
            )
            .await
            .unwrap();
            let type_key = || async {
                let status = owner.status().await.unwrap();
                owner
                    .submit(
                        Envelope {
                            session_id: status.session_id,
                            generation_id: status.generation_id,
                            scene_revision: status.scene_revision,
                            observation_id: status.observation_id,
                            seq: status.next_seq,
                            command_id: status.next_seq.to_string(),
                        },
                        Update::Ready(Action::Key {
                            chord: vec!["a".into()],
                        }),
                    )
                    .await
                    .unwrap()
            };
            owner.observe(Default::default()).await.unwrap();
            display.editor(0, std::process::id()).unwrap();
            state.focus.store(0, Relaxed);
            assert_eq!(
                type_key().await,
                ResultMsg::Failed("protected_entry".into())
            );
            state.focus.store(3, Relaxed);
            owner.observe(Default::default()).await.unwrap();
            assert_eq!(
                type_key().await,
                ResultMsg::Failed("protected_entry".into())
            );
            display.focus(first).unwrap();
            owner.observe(Default::default()).await.unwrap();
            assert!(matches!(type_key().await, ResultMsg::Nack { .. }));
            assert!(owner.status().await.unwrap().review_id.is_some());
            owner.stop().await.unwrap();
        }

        #[tokio::test]
        async fn x11_protection_survives_a_stalled_xid_lookup() {
            if !x11_child("atspi::bus::x11_protection_survives_a_stalled_xid_lookup") {
                return;
            }
            let (_bus, state) = fixture().await;
            let display = crate::x11::Display::new().unwrap();
            display.editor(0, std::process::id()).unwrap();
            state.stall_extents.store(true, Relaxed);
            let evidence = || {
                tokio::time::timeout(STATELESS_TIMEOUT * 3, display.desktop.text_entry_evidence())
            };
            assert_eq!(
                evidence().await.unwrap().unwrap(),
                TextEntryEvidence::Protected
            );
            assert_eq!(state.stalled_calls.load(Relaxed), 0);
            // A clear result still requires the XID and its matching bounds.
            state.focus.store(2, Relaxed);
            assert_eq!(
                evidence().await.unwrap().unwrap(),
                TextEntryEvidence::Unavailable
            );
            assert!(state.stalled_calls.load(Relaxed) > 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn x11_entry_requires_verified_foreground_for_clear() {
            if !x11_child("atspi::bus::x11_entry_requires_verified_foreground_for_clear") {
                return;
            }
            let (_bus, state) = fixture().await;
            let display = Arc::new(crate::x11::Display::new().unwrap());
            let desktop = &display.desktop;
            let first = display.editor(0, std::process::id()).unwrap();
            for (index, expected) in [
                TextEntryEvidence::Protected,
                TextEntryEvidence::Protected,
                TextEntryEvidence::Clear,
                TextEntryEvidence::Unavailable,
            ]
            .into_iter()
            .enumerate()
            {
                state.focus.store(index, Relaxed);
                assert_eq!(desktop.text_entry_evidence().await.unwrap(), expected);
            }
            state.focus.store(2, Relaxed);
            // Even the same process and bounds cannot authorize a different XID.
            display.editor(0, std::process::id()).unwrap();
            *state.switch_focus.lock().unwrap() = Some((display.clone(), first));
            assert_eq!(
                desktop.text_entry_evidence().await.unwrap(),
                TextEntryEvidence::Unavailable
            );
            display.editor(0, std::process::id() + 1).unwrap();
            assert_eq!(
                desktop.text_entry_evidence().await.unwrap(),
                TextEntryEvidence::Unavailable
            );
            display.editor(210, std::process::id()).unwrap();
            assert_eq!(
                desktop.text_entry_evidence().await.unwrap(),
                TextEntryEvidence::Unavailable
            );
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn x11_snapshot_checks_wm_class_before_reading_the_tree() {
            if !x11_child("atspi::bus::x11_snapshot_checks_wm_class_before_reading_the_tree") {
                return;
            }
            let (_bus, state) = fixture().await;
            let display = crate::x11::Display::new().unwrap();
            display.editor(0, std::process::id()).unwrap();
            let provider = semantic::platform(Instant::now()).unwrap();
            for excluded in [" nativeEDITOR ", "Fixture-Instance", "Fixture Editor"] {
                assert!(
                    matches!(
                        provider
                            .snapshot(BINDING.reference, 8, &[excluded.into()], LIMITS)
                            .await,
                        Err(DesktopError::Unavailable(_))
                    ),
                    "{excluded}"
                );
            }
            assert_eq!(state.window_reads.load(Relaxed), 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn x11_snapshot_preserves_only_verified_foreground_geometry() {
            if !x11_child("atspi::bus::x11_snapshot_preserves_only_verified_foreground_geometry") {
                return;
            }
            let (_bus, state) = fixture().await;
            let display = crate::x11::Display::new().unwrap();
            let desktop = &display.desktop;
            let xid = display.editor(0, std::process::id()).unwrap();
            let frame = desktop.observe(Default::default()).await.unwrap();
            let binding = desktop.binding().reference;
            let provider = semantic::platform(Instant::now()).unwrap();
            let sample = provider.snapshot(binding, 8, &[], LIMITS).await.unwrap();
            let identity = desktop.window_identity(&frame).unwrap();
            assert_eq!(sample.window, identity);
            assert_eq!(sample.window.id, xid.to_string());
            assert_eq!(sample.window.app.as_deref(), Some("NativeEditor"));
            assert_eq!(
                sample.nodes[0].bounds,
                Some(
                    desktop
                        .window_geometry(frame.observation_id)
                        .unwrap()
                        .outer_bounds
                )
            );

            let reads = state.window_reads.load(Relaxed);
            for (x, pid) in [
                (210, std::process::id()),
                (0, std::process::id() + 1),
                (0, 0),
            ] {
                display.editor(x, pid).unwrap();
                assert!(matches!(
                    provider.snapshot(binding, 8, &[], LIMITS).await,
                    Err(DesktopError::Unavailable(_))
                ));
            }
            assert_eq!(state.window_reads.load(Relaxed), reads);
        }

        #[tokio::test]
        async fn availability_and_protected_entry_use_the_native_provider() {
            let test = "atspi::bus::availability_and_protected_entry_use_the_native_provider";
            if std::env::var(CHILD).as_deref() != Ok(test) {
                run_private_bus(test);
                return;
            }
            let missing = semantic::platform(Instant::now()).expect("private session bus");
            assert!(matches!(
                missing.snapshot(BINDING.reference, 8, &[], LIMITS).await,
                Err(DesktopError::Unavailable(_))
            ));
            let missing_entry = missing.focused_entry().await.unwrap();
            assert_eq!(missing_entry.sample.state, EntryState::Unavailable);
            assert_eq!(missing_entry.sample.reason, Some(EntryReason::QueryFailed));
            assert!(missing_entry.window.is_none());

            let (_bus, state) = fixture().await;
            let provider = semantic::platform(Instant::now()).expect("AT-SPI candidate");
            let sample = provider
                .semantic_only(false, BINDING, 8, &[], LIMITS)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(sample.binding, BINDING.reference);
            assert_eq!(sample.topology_revision, 8);
            assert!(!sample.truncated);
            assert_eq!(sample.nodes.len(), 5);
            for node in &sample.nodes[1..=2] {
                assert!(node.protected && node.name.is_none());
                assert!(
                    !sample
                        .nodes
                        .iter()
                        .any(|child| child.parent == Some(node.id))
                );
            }
            assert!(sample.nodes[3].name.is_none());
            assert_eq!(sample.nodes[4].name.as_deref(), Some("Done"));
            assert!(
                !serde_json::to_string(&sample)
                    .unwrap()
                    .contains("fixture-secret")
            );
            for (index, expected) in [
                EntryState::Protected,
                EntryState::Protected,
                EntryState::Clear,
                EntryState::Unavailable,
                EntryState::Unavailable,
            ]
            .into_iter()
            .enumerate()
            {
                state.focus.store(index, Relaxed);
                let entry = provider.focused_entry().await.unwrap();
                assert_eq!(entry.sample.source, EntrySource::AtSpi);
                assert_eq!(entry.sample.state, expected);
                assert_eq!(
                    entry.sample.reason.is_some(),
                    expected == EntryState::Unavailable
                );
                assert_eq!(entry.window.is_none(), expected == EntryState::Unavailable);
            }
            assert_eq!(state.app_reads.load(Relaxed), 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn excluded_or_unidentified_apps_are_refused_before_semantic_content() {
            let test =
                "atspi::bus::excluded_or_unidentified_apps_are_refused_before_semantic_content";
            if std::env::var(CHILD).as_deref() != Ok(test) {
                run_private_bus(test);
                return;
            }
            let (_bus, state) = fixture().await;
            let provider = semantic::platform(Instant::now()).unwrap();
            for unidentified in [false, true] {
                state.unidentified.store(unidentified, Relaxed);
                assert!(matches!(
                    provider
                        .semantic_only(false, BINDING, 8, &[" fixture EDITOR ".into()], LIMITS)
                        .await,
                    Err(DesktopError::Unavailable(_))
                ));
            }
            assert_eq!(state.app_reads.load(Relaxed), 2);
            assert_eq!(state.window_reads.load(Relaxed), 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
            state.unidentified.store(false, Relaxed);
            // The window's title is not an application identifier.
            let sample = provider
                .snapshot(BINDING.reference, 8, &["Fixture window".into()], LIMITS)
                .await
                .unwrap();
            assert_eq!(sample.window.app.as_deref(), Some("Fixture Editor"));
            assert!(!sample.truncated);
            assert!(state.window_reads.load(Relaxed) > 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
        }
    }
}

// Exercise the private Stage 2 stream without exporting a test API or changing
// the capture-only backend. Deterministic tests replace only the device endpoint.
#[cfg(feature = "wayland")]
mod physical {
    include!("../src/desktop/wayland/physical.rs");
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;
    use tokio::time::timeout;

    fn socket_device(path: &Path) -> io::Result<Option<Device>> {
        let socket = std::os::unix::net::UnixStream::connect(path)?;
        socket.set_nonblocking(true)?;
        Ok(Some(Device {
            file: std::os::fd::OwnedFd::from(socket).into(),
            group: path.display().to_string(),
            escape: true,
            buttons_only: false,
        }))
    }

    #[test]
    fn spi_transport_and_usb_spoofs_require_real_ancestry() {
        let spi = Path::new("/sys/devices/platform/controller/spi_master/spi2/spi2.0/input/input4");
        assert_eq!(
            source(spi, "001c\n", "SPI keyboard"),
            Some(InterventionSource::Evdev)
        );
        assert_eq!(source(spi, "0003", "USB Keyboard"), None);
        let fake = Path::new("/sys/devices/virtual/input/input9");
        assert_eq!(source(fake, "0003", "USB Optical Mouse"), None);
        let usb = Path::new("/sys/devices/pci0000:00/usb1/1-3/input/input9");
        assert_eq!(source(usb, "0003", "USB vIrTuAl HID keyboard"), None);
    }

    #[test]
    fn capability_words_preserve_high_bits_on_both_kernel_abis() {
        for (width, words, overflow) in [
            (32, "80000000 1 80000000", "100000000"),
            (
                64,
                "8000000000000000 1 8000000000000000",
                "10000000000000000",
            ),
        ] {
            let map = Bitmap::parse(words, width).unwrap();
            for bit in [width - 1, width, 3 * width - 1] {
                assert!(map.has(bit));
            }
            for bit in [0, width + 1, 2 * width, 3 * width] {
                assert!(!map.has(bit));
            }
            for bad in [overflow, "-1", "1g", "0x10", "1_0"] {
                assert!(matches!(Bitmap::parse(&format!("2 {bad} 3"), width),
                    Err(e) if e.kind() == io::ErrorKind::InvalidData));
            }
        }
    }

    #[test]
    fn tool_and_contact_edges_never_impersonate_keyboard_activity() {
        for buttons_only in [false, true] {
            let mut motion = (0., 0.);
            for code in (0x140..=0x148).chain([BTN_TOUCH]).chain(0x14d..=0x14f) {
                for value in [1, 2, 0] {
                    let bytes = tests::record(10, EV_KEY, code, value);
                    assert!(
                        read_sample(&bytes[..], buttons_only, &mut motion)
                            .unwrap()
                            .is_none(),
                        "code {code:#x} value {value}"
                    );
                }
            }
            let esc = tests::record(20, EV_KEY, KEY_ESC, 1);
            assert_eq!(
                read_sample(&esc[..], buttons_only, &mut motion)
                    .unwrap()
                    .is_none(),
                buttons_only
            );
        }
    }

    #[tokio::test]
    #[ignore = "Explicit local probe of real evdev nodes, no Escape or release proof"]
    async fn real_evdev_read_only_open_probe() {
        let mut input = WAYLAND_MONITOR.sync_scope(true, events);
        // Fail on startup error, without waiting for or logging user input.
        if let Some(item) = futures::FutureExt::now_or_never(input.next()) {
            item.expect("evdev ended at startup").unwrap();
        }
        let mut devices = Vec::new();
        for fd in fs::read_dir("/proc/self/fd").unwrap() {
            let fd = fd.unwrap();
            let Ok(path) = fs::read_link(fd.path()) else {
                continue;
            };
            if path.parent() != Some(Path::new("/dev/input")) {
                continue;
            }
            let info =
                fs::read_to_string(Path::new("/proc/self/fdinfo").join(fd.file_name())).unwrap();
            let flags = info
                .lines()
                .find_map(|line| line.strip_prefix("flags:"))
                .unwrap();
            let flags = i32::from_str_radix(flags.trim(), 8).unwrap();
            assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
            assert_ne!(flags & libc::O_NONBLOCK, 0);
            assert_ne!(flags & libc::O_CLOEXEC, 0);
            devices.push(path);
        }
        assert!(!devices.is_empty());
        devices.sort();
        eprintln!("Read-only evdev nodes {devices:?}");
    }

    #[tokio::test]
    async fn hotplug_adds_a_second_keyboard_and_removal_terminates_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let first = UnixListener::bind(dir.path().join("event0")).unwrap();
        let mut input = monitor(dir.path(), socket_device);
        let path = dir.path().join("event10");
        timeout(Duration::from_secs(3), async {
            let (mut a, _) = first.accept().await.unwrap();
            a.write_all(&tests::record(10_000, 1, 1, 1)).await.unwrap();
            let down = input.next().await.unwrap().unwrap();
            let second = UnixListener::bind(&path).unwrap();
            let (event, _b) = tokio::join!(input.next(), async {
                let (mut b, _) = second.accept().await.unwrap();
                b.write_all(&tests::record(10_000, 1, 1, 1)).await.unwrap();
                b
            });
            assert_eq!(event.unwrap().unwrap().kind, down.kind);
            std::fs::remove_file(path).unwrap();
            assert!(matches!(
                input.next().await,
                Some(Err(DesktopError::Backend(_)))
            ));
            assert!(input.next().await.is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn i2c_split_clickpad_reports_only_physical_button_edges() {
        let dir = tempfile::tempdir().unwrap();
        let _keyboard = UnixListener::bind(dir.path().join("event0")).unwrap();
        let pad = UnixListener::bind(dir.path().join("event1")).unwrap();
        let mut input = monitor(dir.path(), |path| {
            let mut device = socket_device(path)?.unwrap();
            if path.ends_with("event1") {
                let input = Path::new("/sys/devices/platform/i2c-3/3-0015/input/input7");
                assert_eq!(
                    source(input, "0018", "I2C HID Touchpad"),
                    Some(InterventionSource::Evdev)
                );
                // The keyboard is on event0. This second interface advertises
                // EV_ABS + EV_KEY, three buttons, touch and finger, but no REL.
                let bitmap = |s| Bitmap::parse(s, 64);
                let keys = bitmap("420 70000 0 0 0 0")?;
                let rel = bitmap("0")?;
                let props = bitmap("4")?;
                assert!(!clickpad(&bitmap("9")?, &bitmap("0")?, &props)); // pure EV_ABS
                device.escape = keys.has(KEY_ESC.into());
                assert!(![0, 1, 6, 8].into_iter().any(|axis| rel.has(axis)));
                device.buttons_only = clickpad(&bitmap("b")?, &keys, &props);
                assert!(!device.escape && device.buttons_only);
            }
            Ok(Some(device))
        });
        timeout(Duration::from_secs(3), async {
            let (mut feed, _) = pad.accept().await.unwrap();
            for (ty, code) in [
                (1, 0x14a),
                (1, 0x145),
                (1, 0x14d),
                (3, 0),
                (3, 1),
                (3, 0x35),
                (1, KEY_ESC),
                (2, 8),
                (2, 0),
            ] {
                for value in [1, 0] {
                    feed.write_all(&tests::record(10, ty, code, value))
                        .await
                        .unwrap();
                }
            }
            feed.write_all(&tests::record(10, 0, 0, 0)).await.unwrap();
            for (code, button) in [
                (BTN_LEFT, MouseButton::Left),
                (BTN_RIGHT, MouseButton::Right),
                (BTN_MIDDLE, MouseButton::Middle),
            ] {
                for pressed in [true, false].repeat(3) {
                    // A mirrored or repeated edge must not create another press.
                    for _ in 0..2 {
                        feed.write_all(&tests::record(20, 1, code, i32::from(pressed)))
                            .await
                            .unwrap();
                    }
                    let event = input.next().await.unwrap().unwrap();
                    assert_eq!(event.source, InputSource::Physical);
                    assert_eq!(
                        event.kind,
                        InputKind::Button {
                            button,
                            pressed,
                            on_overlay: false
                        }
                    );
                }
            }
            feed.write_all(&tests::record(30, 0, 3, 0)).await.unwrap();
            assert!(matches!(
                input.next().await,
                Some(Err(DesktopError::Backend(_)))
            ));
            assert!(input.next().await.is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mirrored_diagonals_dedup_at_report_time_and_clear_between_frames() {
        let dir = tempfile::tempdir().unwrap();
        let left = UnixListener::bind(dir.path().join("event0")).unwrap();
        let right = UnixListener::bind(dir.path().join("event1")).unwrap();
        let mut input = monitor(dir.path(), |path| {
            let mut device = socket_device(path)?.unwrap();
            device.group = "usb-1-3".into();
            Ok(Some(device))
        });
        timeout(Duration::from_secs(3), async {
            let (mut a, _) = left.accept().await.unwrap();
            let (mut b, _) = right.accept().await.unwrap();
            for (feed, us) in [(&mut a, 100), (&mut b, 300)] {
                for (code, value) in [(0, 4), (1, -3)] {
                    feed.write_all(&tests::record(us, EV_REL, code, value))
                        .await
                        .unwrap();
                }
                feed.write_all(&tests::record(1000, EV_SYN, SYN_REPORT, 0))
                    .await
                    .unwrap();
                if us == 100 {
                    let first = input.next().await.unwrap().unwrap();
                    assert_eq!(first.server_time_ms, Some(1));
                    assert_eq!(first.kind, InputKind::Motion { dx: 4., dy: -3. });
                }
            }
            // The second fd mirrored that vector. Its next single-axis report
            // is independent, even when followed by an empty SYN_REPORT.
            for (ty, code, value) in [
                (EV_REL, 1, 2),
                (EV_SYN, SYN_REPORT, 0),
                (EV_SYN, SYN_REPORT, 0),
                (EV_REL, 8, -1),
            ] {
                b.write_all(&tests::record(2000, ty, code, value))
                    .await
                    .unwrap();
            }
            let next = input.next().await.unwrap().unwrap();
            assert_eq!(next.server_time_ms, Some(2));
            assert_eq!(next.kind, InputKind::Motion { dx: 0., dy: 2. });
            assert_eq!(
                input.next().await.unwrap().unwrap().kind,
                InputKind::Scroll { delta: -1 }
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pending_rel_is_never_flushed_on_eof_half_packet_or_syn_dropped() {
        let report = tests::record(101, EV_SYN, SYN_REPORT, 0);
        let loss = tests::record(101, EV_SYN, SYN_DROPPED, 0);
        for (tail, reason) in [
            (&[][..], "incomplete evdev record"),
            (&report[..report.len() / 2], "incomplete evdev record"),
            (&loss[..], "SYN_DROPPED"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let node = UnixListener::bind(dir.path().join("event0")).unwrap();
            let mut input = monitor(dir.path(), socket_device);
            let (mut feed, _) = node.accept().await.unwrap();
            feed.write_all(&tests::record(100, EV_REL, 0, 20))
                .await
                .unwrap();
            feed.write_all(tail).await.unwrap();
            drop(feed);
            let first = timeout(Duration::from_secs(2), input.next()).await.unwrap();
            assert!(matches!(first, Some(Err(DesktopError::Backend(e))) if e.contains(reason)));
            assert!(input.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn unlink_or_same_path_inode_swap_is_terminal_with_open_feed() {
        for swap in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("event0");
            let replacement = dir.path().join("replacement");
            let node = UnixListener::bind(&path).unwrap();
            let _new = UnixListener::bind(&replacement).unwrap();
            let mut input = monitor(dir.path(), socket_device);
            let (_live, _) = node.accept().await.unwrap();
            if swap {
                let old = path.metadata().unwrap().ino();
                fs::rename(replacement, &path).unwrap();
                assert_ne!(path.metadata().unwrap().ino(), old);
            } else {
                fs::remove_file(&path).unwrap();
            }
            let loss = timeout(Duration::from_secs(2), input.next()).await.unwrap();
            assert!(
                matches!(loss, Some(Err(DesktopError::Backend(e))) if e.contains("device removed"))
            );
            assert!(input.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn eacces_is_unavailable_at_startup_and_terminal_on_hotplug() {
        // Inject the kernel error at open so the result is identical under root.
        fn open(path: &Path) -> io::Result<Option<Device>> {
            if path.ends_with("event1") {
                return Err(io::Error::from_raw_os_error(libc::EACCES));
            }
            socket_device(path)
        }
        let dir = tempfile::tempdir().unwrap();
        let _node = UnixListener::bind(dir.path().join("event0")).unwrap();
        let mut live = monitor(dir.path(), open);
        let _denied = UnixListener::bind(dir.path().join("event1")).unwrap();
        let mut startup = monitor(dir.path(), open);
        let reason = io::Error::from_raw_os_error(libc::EACCES).to_string();
        assert!(
            matches!(startup.next().await, Some(Err(DesktopError::Unavailable(e))) if e.contains(&reason))
        );
        assert!(startup.next().await.is_none());
        let loss = timeout(Duration::from_secs(2), live.next()).await.unwrap();
        assert!(matches!(loss, Some(Err(DesktopError::Backend(e))) if e.contains(&reason)));
        assert!(live.next().await.is_none());
    }

    #[tokio::test]
    async fn motion_waits_for_each_fds_report_but_keys_and_scroll_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let a = UnixListener::bind(dir.path().join("event0")).unwrap();
        let b = UnixListener::bind(dir.path().join("event1")).unwrap();
        let mut input = monitor(dir.path(), socket_device);
        timeout(Duration::from_secs(3), async {
            let (mut first, _) = a.accept().await.unwrap();
            let (mut second, _) = b.accept().await.unwrap();
            for (ty, code, value) in [
                (2, 0, -4),
                (2, 0, 1),
                (3, 0, 500),   // ABS_X must not enter the pending vector.
                (1, 0x14a, 1), // BTN_TOUCH on a mixed interface
                (1, 0x145, 1),
                (1, 1, 1),
                (2, 8, 1),
            ] {
                first
                    .write_all(&tests::record(100, ty, code, value))
                    .await
                    .unwrap();
            }
            assert!(matches!(input.next().await.unwrap().unwrap().kind,
                InputKind::Key { key, pressed: true } if key == "Escape"));
            assert_eq!(
                input.next().await.unwrap().unwrap().kind,
                InputKind::Scroll { delta: 1 }
            );
            second
                .write_all(&tests::record(100, 2, 1, -2))
                .await
                .unwrap();
            second
                .write_all(&tests::record(100, 0, 0, 0))
                .await
                .unwrap();
            assert_eq!(
                input.next().await.unwrap().unwrap().kind,
                InputKind::Motion { dx: 0., dy: -2. }
            );
            first.write_all(&tests::record(100, 2, 1, 5)).await.unwrap();
            first.write_all(&tests::record(100, 0, 0, 0)).await.unwrap();
            assert_eq!(
                input.next().await.unwrap().unwrap().kind,
                InputKind::Motion { dx: -3., dy: 5. }
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mirrored_escape_preserves_release_and_the_next_press_interval() {
        let dir = tempfile::tempdir().unwrap();
        let a = UnixListener::bind(dir.path().join("event8")).unwrap();
        let b = UnixListener::bind(dir.path().join("event9")).unwrap();
        let mut input = monitor(dir.path(), |path| {
            let mut device = socket_device(path)?.unwrap();
            device.group = "same port".into();
            Ok(Some(device))
        });
        timeout(Duration::from_secs(3), async {
            let (mut first, _) = a.accept().await.unwrap();
            let (mut other, _) = b.accept().await.unwrap();
            first
                .write_all(&tests::record(10_000, 1, 1, 1))
                .await
                .unwrap();
            let down = input.next().await.unwrap().unwrap();
            for (us, value) in [(10_100, 1), (15_000, 2), (25_000, 0), (90_000, 1)] {
                other
                    .write_all(&tests::record(us, 1, 1, value))
                    .await
                    .unwrap();
            }
            let up = input.next().await.unwrap().unwrap();
            let next = input.next().await.unwrap().unwrap();
            assert_eq!(
                up.kind,
                InputKind::Key {
                    key: "Escape".into(),
                    pressed: false
                }
            );
            assert_eq!(next.kind, down.kind);
            assert_eq!(
                next.server_time_ms.unwrap() - down.server_time_ms.unwrap(),
                80
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn held_escape_then_eof_or_loss_of_sync_is_terminal() {
        for dropped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let keyboard = UnixListener::bind(dir.path().join("event1")).unwrap();
            let mut input = monitor(dir.path(), socket_device);
            timeout(Duration::from_secs(3), async {
                let (mut feed, _) = keyboard.accept().await.unwrap();
                feed.write_all(&tests::record(123_000, 1, 1, 1))
                    .await
                    .unwrap();
                let down = input.next().await.unwrap().unwrap();
                assert_eq!(down.source, InputSource::Physical);
                assert_eq!(down.server_time_ms, Some(123));
                assert_eq!(
                    down.kind,
                    InputKind::Key {
                        key: "Escape".into(),
                        pressed: true
                    }
                );
                if dropped {
                    feed.write_all(&tests::record(130_000, 0, 3, 0))
                        .await
                        .unwrap();
                } else {
                    drop(feed);
                }
                assert!(matches!(
                    input.next().await,
                    Some(Err(DesktopError::Backend(_)))
                ));
                assert!(input.next().await.is_none());
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn unavailable_without_a_verified_escape_device() {
        let dir = tempfile::tempdir().unwrap();
        let _mouse = UnixListener::bind(dir.path().join("event0")).unwrap();
        let mut input = monitor(dir.path(), |path| {
            let mut mouse = socket_device(path)?.unwrap();
            mouse.escape = false;
            Ok(Some(mouse))
        });
        assert!(matches!(
            input.next().await,
            Some(Err(DesktopError::Unavailable(_)))
        ));
        assert!(input.next().await.is_none());
    }
}

#[cfg(feature = "wayland")]
#[tokio::test]
async fn wayland_evdev_requires_explicit_session_opt_in() {
    let config = deskdive::config::ControlSettings::default();
    assert!(!config.wayland_monitor);
    for mut stream in [
        physical::events(),
        physical::WAYLAND_MONITOR.sync_scope(config.wayland_monitor, physical::events),
    ] {
        assert!(matches!(
            stream.next().await,
            Some(Err(desktop::DesktopError::Unavailable(_)))
        ));
        assert!(stream.next().await.is_none());
    }
}

#[cfg(feature = "wayland")]
#[test]
fn wayland_stage_three_and_four_require_every_independent_proof() {
    use desktop::{InterventionCapability, InterventionSource, WaylandEvidence};
    use std::time::Duration;

    let complete = WaylandEvidence {
        clean_exclusion: true,
        live_takeover: Some(InterventionCapability {
            source: InterventionSource::Evdev,
            relinquishment_bound: Duration::from_millis(100),
        }),
        compositor_authorized: true,
        pointer_verified: true,
        release_verified: true,
        hold_verified: true,
        trusted_presentation: true,
        physical_approval: true,
        focus_and_hit_ownership: true,
    };
    assert!(!deskdive::config::ControlSettings::default().wayland_input);
    assert!(!complete.capabilities(false).input_injection);
    assert!(!complete.supports_hold(false));
    assert!(!complete.supports_confirmation(false));
    // All proofs supplied is a hypothetical positive control for the gate.
    assert!(complete.capabilities(true).input_injection);
    assert!(complete.supports_hold(true));
    assert!(complete.supports_confirmation(true));
    for (missing, evidence) in [
        (
            "live takeover",
            WaylandEvidence {
                live_takeover: None,
                ..complete
            },
        ),
        (
            "compositor authorization",
            WaylandEvidence {
                compositor_authorized: false,
                ..complete
            },
        ),
        (
            "pointer verification",
            WaylandEvidence {
                pointer_verified: false,
                ..complete
            },
        ),
        (
            "release verification",
            WaylandEvidence {
                release_verified: false,
                ..complete
            },
        ),
    ] {
        assert!(!evidence.capabilities(true).input_injection, "{missing}");
        assert!(!evidence.supports_hold(true), "{missing}");
        assert!(!evidence.supports_confirmation(true), "{missing}");
    }
    for source in [InterventionSource::XInput2, InterventionSource::Fake] {
        let evidence = WaylandEvidence {
            live_takeover: Some(InterventionCapability {
                source,
                relinquishment_bound: Duration::from_millis(50),
            }),
            ..complete
        };
        assert!(evidence.capabilities(true).intervention.is_none());
        assert!(!evidence.capabilities(true).physical_input_monitoring);
        assert!(!evidence.capabilities(true).input_injection);
        assert!(!evidence.supports_hold(true));
        assert!(!evidence.supports_confirmation(true));
    }
    let hold_unproven = WaylandEvidence {
        hold_verified: false,
        ..complete
    };
    assert!(hold_unproven.capabilities(true).input_injection);
    assert!(!hold_unproven.supports_hold(true));
    for (missing, evidence) in [
        (
            "clean exclusion",
            WaylandEvidence {
                clean_exclusion: false,
                ..complete
            },
        ),
        (
            "trusted presentation",
            WaylandEvidence {
                trusted_presentation: false,
                ..complete
            },
        ),
        (
            "physical approval",
            WaylandEvidence {
                physical_approval: false,
                ..complete
            },
        ),
        (
            "focus and hit ownership",
            WaylandEvidence {
                focus_and_hit_ownership: false,
                ..complete
            },
        ),
    ] {
        assert!(evidence.capabilities(true).input_injection);
        assert!(!evidence.supports_confirmation(true), "{missing}");
    }
}

#[cfg(feature = "wayland")]
#[tokio::test]
async fn forced_wayland_remains_capture_only_on_unproven_gnome_and_kde() {
    use deskdive::{
        config::ControlSettings,
        control::{ActionPacing, HeldGroup, HeldKeys},
        desktop::{
            AppCoverage, Capabilities, CheckResult, DesktopBackend, DesktopError, MouseButton,
            Primitive, wayland::CaptureTool,
        },
        session::{self, Session},
    };
    use tokio_util::sync::CancellationToken;

    let test = "forced_wayland_remains_capture_only_on_unproven_gnome_and_kde";
    if std::env::var(XVFB_CHILD).as_deref() != Ok(test) {
        for compositor in ["GNOME", "KDE"] {
            run_xvfb(
                test,
                &[
                    ("XDG_CURRENT_DESKTOP", compositor),
                    ("XDG_SESSION_TYPE", "wayland"),
                    ("WAYLAND_DISPLAY", "unproven-wayland"),
                ],
            );
        }
        return;
    }
    // The private registry can advertise a Guide protocol. No portal,
    // compositor input mechanism, evdev device, or trusted UI is supplied.
    let socket = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap())
        .join("unproven-wayland");
    let kde = std::env::var("XDG_CURRENT_DESKTOP").unwrap() == "KDE";
    let server = wayland_registry_server(UnixListener::bind(&socket).unwrap(), kde);
    assert!(session::wayland_reachable() && session::x11_reachable());
    let x11 = x11::Display::new().unwrap();
    let (obs, pin) = x11.target().await.unwrap();
    assert!(x11.desktop.supports_hold());
    let pointer = x11.pointer_mask();
    let keys = x11.keymap();
    session::set_requested(Session::Wayland);
    let opt_in = ControlSettings {
        wayland_monitor: true,
        wayland_input: true,
        ..Default::default()
    };
    let expected_tool = if kde {
        CaptureTool::KWin
    } else {
        CaptureTool::Portal
    };
    for d in [
        desktop::desktop_for(Session::Wayland).unwrap(),
        desktop::platform_desktop_with_settings(&opt_in).unwrap(),
    ] {
        assert_eq!(d.capture_backend(), Some(expected_tool.name()));
        assert_eq!(
            d.capabilities(),
            Capabilities {
                capture: true,
                ..Default::default()
            }
        );
        assert!(!d.supports_hold());
        assert!(d.held_inputs().is_none());
        let apps = ["private".into()];
        d.configure_exclusions(&[]).unwrap();
        assert_eq!(d.app_coverage(obs.bounds, &[]), AppCoverage::Covered);
        assert_eq!(d.app_coverage(obs.bounds, &apps), AppCoverage::Uncertain);
        assert_eq!(
            d.check_app_exclusion(obs.bounds, &apps),
            CheckResult::Unavailable
        );
        assert!(matches!(
            d.configure_exclusions(&apps),
            Err(DesktopError::Unavailable(_))
        ));
        assert_eq!(d.preflight(&pin).await, CheckResult::Unavailable);
        let press = Primitive::Press {
            button: MouseButton::Left,
        };
        assert!(matches!(
            d.apply(obs.observation_id, press.clone(), CancellationToken::new())
                .await,
            Err(DesktopError::Unavailable(_))
        ));
        assert!(matches!(
            d.apply_paced(
                obs.observation_id,
                press,
                ActionPacing::Calm,
                CancellationToken::new()
            )
            .await,
            Err(DesktopError::Unavailable(_))
        ));
        assert!(matches!(
            d.press_group(
                HeldGroup::Keys {
                    keys: HeldKeys::One(["y".into()]),
                    modifier: None
                },
                pin.clone(),
                CancellationToken::new()
            )
            .await,
            Err(DesktopError::Unavailable(_))
        ));
        d.release_all_inputs().await.unwrap();
        assert_eq!(x11.pointer_mask(), pointer);
        assert_eq!(x11.keymap(), keys);
    }
    // Even a reachable X11 overlay and advertised layer-shell cannot supply
    // the selected Wayland compositor's trusted confirmation provenance.
    assert_eq!(desktop::wayland::has_layer_shell(), Some(kde));
    let overlay = deskdive::overlay::platform_overlay().unwrap();
    assert!(!overlay.supports_confirmation());
    assert!(overlay.active_trusted().is_none());
    UnixStream::connect(socket)
        .unwrap()
        .write_all(b"stop server!")
        .unwrap();
    server.join().unwrap();
}

#[cfg(feature = "wayland")]
fn wayland_registry_server(listener: UnixListener, advertise: bool) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            // Session detection connects without a handshake.
            let mut request = [0; 12];
            if stream.read_exact(&mut request).is_err() {
                continue;
            }
            if &request == b"stop server!" {
                break;
            }
            let registry = u32::from_ne_bytes(request[8..].try_into().unwrap());
            stream.read_exact(&mut request).unwrap();
            let mut response = Vec::new();
            if advertise {
                // wl_registry.global(name, interface, version)
                let interface = b"zwlr_layer_shell_v1\0";
                response.extend(
                    [registry, 40 << 16, 1, 20]
                        .into_iter()
                        .flat_map(u32::to_ne_bytes),
                );
                response.extend(interface);
                response.extend(4u32.to_ne_bytes());
            }
            // wl_callback.done for wl_display.sync
            response.extend(&request[8..]);
            response.extend((12u32 << 16).to_ne_bytes());
            response.extend(1u32.to_ne_bytes());
            stream.write_all(&response).unwrap();
            let _ = stream.read(&mut [0]);
        }
    })
}

#[cfg(feature = "wayland")]
fn doctor(advertise: bool) -> serde_json::Value {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wayland-test");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = wayland_registry_server(listener, advertise);
    let config = dir.path().join("offline.toml");
    std::fs::write(
        &config,
        "[routing]\nspeech='disabled'\nbrain='disabled'\nmotor='direct'\nverify='os'\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_deskdive"))
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "wayland")
        .args(["doctor", "--json", "--session", "wayland", "--config"])
        .arg(config)
        .output()
        .unwrap();
    UnixStream::connect(socket)
        .unwrap()
        .write_all(b"stop server!")
        .unwrap();
    server.join().unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

#[cfg(feature = "wayland")]
#[test]
fn doctor_distinguishes_layer_shell_from_capture_and_input() {
    for advertised in [false, true] {
        let report = doctor(advertised);
        let checks = report["checks"].as_array().unwrap();
        let check = |name| {
            checks
                .iter()
                .find(|c| c["name"] == name)
                .unwrap_or_else(|| panic!("{report}"))
        };
        let overlay = check("Wayland overlay");
        assert_eq!(overlay["ok"], advertised);
        let detail = overlay["detail"].as_str().unwrap();
        assert!(detail.contains(if advertised {
            "Guide"
        } else {
            "no zwlr_layer_shell_v1"
        }));
        assert_eq!(check("Input injection")["ok"], false);
        assert_eq!(check("Wayland capture")["ok"], false);
        let monitor = check("Wayland input monitor");
        assert_eq!(monitor["ok"], true);
        assert!(
            monitor["detail"]
                .as_str()
                .unwrap()
                .contains("wayland_monitor = true")
        );
    }
}

#[cfg(feature = "wayland")]
#[test]
fn black_wayland_frame_does_not_blame_xwayland() {
    use deskdive::desktop::wayland::WaylandDesktop;
    let mut image = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 255]));
    let hint = WaylandDesktop::blank_capture_diagnostic(&image).unwrap();
    assert!(hint.contains("monitor") && !hint.contains("XWayland"));
    image.put_pixel(0, 1, image::Rgba([0, 0, 1, 255]));
    assert!(WaylandDesktop::blank_capture_diagnostic(&image).is_none());
}

#[cfg(feature = "wayland")]
#[test]
fn register_refreshes_plasma_5_cache_when_only_kf5_is_installed() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let cache = home.path().join("kbuildsycoca5");
    std::fs::write(&cache, "#!/bin/sh\necho \"$@\" > \"$HOME/refresh\"\n").unwrap();
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_deskdive"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", home.path())
        .arg("register")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("refresh")).unwrap(),
        "--noincremental\n"
    );
}
