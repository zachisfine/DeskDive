//! C3-S. Exercise real Owner, IPC, MCP, inference, logging and daemon boundaries.
//! The desktop and the event clock are synthetic except in the X11 kill queue.
#[path = "fixtures/surface/mod.rs"]
pub mod fixtures;
#[path = "models_motor_fixtures.rs"]
pub mod grounding;
#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    control::{ControlHandle, PauseCause, SessionState},
    desktop::{InputEvent, InputKind, InputSource},
};
use std::{
    sync::Arc,
    time::{Duration, Instant as Wall},
};
use support::Harness;
use tokio::time::Instant;

fn motion(io: &Harness, at: Instant, server_time_ms: Option<u32>, dx: f64) {
    io.input.push(InputEvent {
        at,
        server_time_ms,
        source: InputSource::Physical,
        kind: InputKind::Motion { dx, dy: 0. },
    });
}

async fn watching() -> (Arc<Harness>, ControlHandle) {
    let io = Arc::new(Harness::default());
    let owner = io.start().await;
    owner.command("watch".into()).await.unwrap();
    (io, owner)
}

#[tokio::test(start_paused = true)]
async fn slow_motion_259b() {
    // Sample at the end of each period. Measure physical onset and threshold
    // on the event clock, and threshold -> settled Owner on the wall clock.
    let base = Instant::now();
    for speed in [45_u64, 50, 55, 89] {
        for khz in [1, 2, 4, 8] {
            let (io, owner) = watching().await;
            let onset = Instant::now();
            let hz = khz * 1000;
            let period = Duration::from_micros(1_000_000 / hz);
            let expected = 6 * hz / speed + 1;
            let mut crossed = None;
            for index in 1..=expected {
                tokio::time::advance(period).await;
                let start = Wall::now();
                // Derive deltas from absolute positions so the 50 units/s
                // samples land exactly on six, without accumulated input drift.
                let x = |i| (speed * i) as f64 / hz as f64;
                motion(&io, Instant::now(), None, x(index) - x(index - 1));
                let state = owner.status().await.unwrap();
                if state.state == SessionState::Paused {
                    let release = start.elapsed();
                    assert_eq!(state.pause_cause, Some(PauseCause::PhysicalTakeover));
                    assert!(io.trace.lock().unwrap().contains(&"release"));
                    assert!(release <= Duration::from_millis(100));
                    crossed = Some(index);
                    println!(
                        "259b speed={speed} hz={hz} onset_us={} event={index} crossing_us={} relinquish_us={}",
                        (onset - base).as_micros(),
                        (Instant::now() - onset).as_micros(),
                        release.as_micros()
                    );
                    break;
                }
                assert_eq!(state.state, SessionState::Running);
            }
            assert_eq!(crossed, Some(expected), "{speed} units/s at {hz} Hz");
            owner.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn jitter_opposition_expiry_wrap_and_backlog() {
    let (io, owner) = watching().await;
    let base = Instant::now();
    for i in 1..=1500 {
        motion(
            &io,
            base + Duration::from_millis(i),
            None,
            if i % 2 == 0 { -1. } else { 1. },
        );
    }
    // A stalled single-thread executor has not consumed any of the queue.
    tokio::time::advance(Duration::from_millis(1500)).await;
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    for dx in [6., -6., 6.] {
        io.physical(InputKind::Motion { dx, dy: 0. });
        assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    }
    // Net displacement -1, but the individual step is outside the deadband.
    io.physical(InputKind::Motion { dx: -7., dy: 0. });
    assert_eq!(
        owner.status().await.unwrap().pause_cause,
        Some(PauseCause::PhysicalTakeover)
    );
    owner.stop().await.unwrap();

    for (us, server, crosses) in [
        ([0, 125_500, 249_999], [None; 3], true),
        ([0, 125_500, 250_000], [None; 3], false),
        ([0, 0, 0], [Some(u32::MAX - 10), Some(5), Some(8)], true),
        ([0, 0, 0], [Some(u32::MAX - 10), Some(5), Some(239)], false),
    ] {
        let (io, owner) = watching().await;
        let start = Instant::now();
        for ((offset, t), dx) in us.into_iter().zip(server).zip([3., 3., 1.]) {
            motion(&io, start + Duration::from_micros(offset), t, dx);
        }
        tokio::time::advance(Duration::from_millis(500)).await;
        let status = owner.status().await.unwrap();
        assert_eq!(
            status.state,
            if crosses {
                SessionState::Paused
            } else {
                SessionState::Running
            },
            "{us:?} {server:?}"
        );
        owner.stop().await.unwrap();
    }
    let (io, owner) = watching().await;
    let start = Instant::now();
    for index in 1..=1100 {
        motion(
            &io,
            start + Duration::from_micros(index * 125),
            None,
            45. / 8000.,
        );
    }
    tokio::time::advance(Duration::from_millis(650)).await;
    assert_eq!(
        owner.status().await.unwrap().pause_cause,
        Some(PauseCause::PhysicalTakeover)
    );
    owner.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn motion_resets_on_pause_resume_and_physical_f8() {
    use deskdive::{
        control::start_control,
        desktop::FakeDesktop,
        models::{
            BrainEvent, ConnectionId, ModelCapabilities,
            brain::{PromptEpoch, history::EpochId},
        },
    };
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            brain_video: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let desktop = Arc::new(FakeDesktop::new());
    let mut cfg = support::config();
    cfg.conversational_pointing = true;
    let owner = start_control(
        cfg,
        desktop.clone(),
        io.clone(),
        None,
        fixtures::models(&io),
    )
    .await
    .unwrap();
    let edge = |dx| desktop.inject_physical(InputKind::Motion { dx, dy: 0. });
    owner.command("watch".into()).await.unwrap();
    edge(6.);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    owner.pause().await.unwrap();
    assert_eq!(owner.status().await.unwrap().state, SessionState::Paused);
    owner.resume().await.unwrap();
    owner.command("describe this".into()).await.unwrap();
    fixtures::until(|| {
        io.brains.lock().unwrap().len() >= 2 && io.brain_inputs.lock().unwrap().len() >= 4
    })
    .await;
    let sender = io.brains.lock().unwrap().last().unwrap().1.clone();
    let epoch = PromptEpoch {
        connection_id: ConnectionId(1),
        prompt_epoch: EpochId(1),
    };
    let frame = desktop.observations().pop().unwrap();
    sender
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: epoch.connection_id,
            prompt_epoch: epoch.prompt_epoch,
        })
        .unwrap();
    sender
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: deskdive::frame::FrameDelivery::Sent(frame.observation_id),
        })
        .unwrap();
    let mut events = owner.events().await.unwrap();
    sender
        .unbounded_send(BrainEvent::TextDelta("visible".into()))
        .unwrap();
    tokio::time::timeout(fixtures::WAIT, events.recv())
        .await
        .unwrap()
        .unwrap();
    edge(6.);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    desktop.inject_physical(fixtures::key("F8"));
    fixtures::until(|| io.pointing_cue.lock().unwrap().is_some()).await;
    edge(18.);
    desktop.inject_physical(InputKind::Key {
        key: "F8".into(),
        pressed: false,
    });
    fixtures::until(|| io.pointing_cue.lock().unwrap().is_none()).await;
    edge(6.);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    edge(1.);
    assert_eq!(
        owner.status().await.unwrap().pause_cause,
        Some(PauseCause::PhysicalTakeover)
    );
    owner.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn review_allows_motion_until_acceptance_then_both_rechecks_relinquish() {
    use deskdive::control::{Action, GrantOwner, Update};
    use std::sync::atomic::Ordering;
    for capture in 1..=2 {
        let io = Arc::new(Harness::default());
        let owner = io.start().await;
        let before = owner.status().await.unwrap();
        owner
            .submit_with_owner(
                GrantOwner::Mcp,
                support::envelope(&before),
                Update::Ready(Action::Key {
                    chord: vec!["Shift".into(), "Delete".into()],
                }),
            )
            .await
            .unwrap();
        let review = owner.status().await.unwrap();
        io.retain_card.store(true, Ordering::Relaxed);
        let edge = |dx| io.physical(InputKind::Motion { dx, dy: 0. });
        edge(20.);
        assert_eq!(owner.status().await.unwrap().state, SessionState::Reviewing);
        let mut results = owner.review_outcomes();
        io.stall_capture.store(true, Ordering::Relaxed);
        io.confirm(review.review_id.unwrap());
        for n in 1..=capture {
            fixtures::until(|| {
                io.trace
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|&&s| s == "capturing")
                    .count()
                    == n
            })
            .await;
            if n < capture {
                io.resume_capture.notify_one();
            }
        }
        edge(6.);
        assert_eq!(owner.status().await.unwrap().state, SessionState::Reviewing);
        edge(1.);
        let paused = owner.status().await.unwrap();
        assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
        assert!(paused.execution_epoch > review.execution_epoch && paused.grant_owner.is_none());
        io.resume_capture.notify_one();
        let (id, _) = tokio::time::timeout(fixtures::WAIT, results.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Some(id), review.review_id);
        assert!(io.applied.lock().unwrap().is_empty());
        owner.stop().await.unwrap();
    }
}

#[path = "fixtures/stress/mod.rs"]
mod stress;

#[tokio::test]
async fn log_flood_and_storage() {
    use stress::metrics;
    if let Some(role) = metrics::worker() {
        return metrics::logging_case(&role);
    }
    for role in ["flood", "rotate", "rename", "exit"] {
        let out = metrics::child("log_flood_and_storage", role, Duration::from_secs(15)).await;
        if role == "flood" {
            metrics::check_drops(&out.stderr);
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sigkill_recovery_queue() {
    use deskdive::{
        control::{HeldGroup, HeldKeys, HoldSpec},
        daemon::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient},
        host::{
            ExternalAction, ExternalReply, ExternalRequest as R, Host, IpcHost, RequestId,
            RequestState,
        },
    };
    use std::{
        fs,
        os::unix::{
            fs::{FileTypeExt, MetadataExt},
            process::ExitStatusExt,
        },
        process::Stdio,
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, BufReader},
        process::Command,
        time::timeout,
    };
    use x11rb::{
        connection::Connection,
        protocol::{
            xproto::{
                AtomEnum, BUTTON_RELEASE_EVENT, ConnectionExt as _, CreateWindowAux, InputFocus,
                KEY_RELEASE_EVENT, KeyButMask, PropMode, WindowClass,
            },
            xtest::ConnectionExt as _,
        },
        wrapper::ConnectionExt as _,
    };

    // -displayfd lets Xvfb claim an unused display atomically. Keep an
    // independent client connected across death so an X reset cannot hide a down.
    let mut server = Command::new("Xvfb")
        .args([
            "-displayfd",
            "1",
            "-terminate",
            "-nolisten",
            "tcp",
            "-screen",
            "0",
            "640x480x24",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut line = String::new();
    timeout(
        fixtures::WAIT,
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    let display = format!(":{}", line.trim().parse::<u32>().unwrap());
    let (x, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = x.setup().roots[screen].root;
    let window = x.generate_id().unwrap();
    x.create_window(
        0,
        window,
        root,
        0,
        0,
        640,
        480,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(0x164572),
    )
    .unwrap()
    .check()
    .unwrap();
    x.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"fixture\0Editor\0",
    )
    .unwrap()
    .check()
    .unwrap();
    x.map_window(window).unwrap().check().unwrap();
    let state = || {
        (
            x.query_keymap().unwrap().reply().unwrap().keys,
            x.query_pointer(root).unwrap().reply().unwrap().mask,
        )
    };
    let clean = ([0_u8; 32], KeyButMask::default());
    let mut leaks = 0;
    for round in 1..=5 {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let config = home.path().join(".config/deskdive");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("deskdive.toml"),
            "version=1\n[routing]\nspeech='disabled'\n[control]\nmax_hold_ms=1000\n[logging]\nmax_file_bytes=0\n",
        ).unwrap();
        let socket = config.join("run/deskdive.sock");
        let client = Arc::new(LocalIpcClient::new(&socket));
        let daemon = || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_deskdive"));
            cmd.env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", home.path())
                .env("XDG_RUNTIME_DIR", home.path())
                .env("DISPLAY", &display)
                .args(["daemon", "run", "--session", "x11", "--json"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            cmd
        };
        let start = || async {
            let mut child = daemon().spawn().unwrap();
            let host = IpcHost::new(client.clone());
            let ready = timeout(Duration::from_secs(20), async {
                loop {
                    if let Some(exit) = child.try_wait().unwrap() {
                        panic!("daemon startup {exit}");
                    }
                    if let Ok(status) = host.daemon_status().await {
                        let instance = status.instance.unwrap();
                        assert_eq!(Some(instance.pid), child.id());
                        return instance;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("daemon ready");
            (child, host, ready)
        };
        assert_eq!(state(), clean);
        let (mut process, host, first) = start().await;
        let lock = fs::File::open(config.join("run/deskdive.sock.lock")).unwrap();
        let runtime = fs::File::open(config.join("run/runtime.lock")).unwrap();
        let inode = socket.metadata().unwrap().ino();
        for f in [&lock, &runtime] {
            assert!(matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)));
        }
        let contender = timeout(fixtures::WAIT, daemon().stderr(Stdio::piped()).output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(contender.status.code(), Some(5), "{contender:?}");
        assert!(String::from_utf8_lossy(&contender.stdout).contains("runtime.lock"));
        assert_eq!(socket.metadata().unwrap().ino(), inode);
        assert_eq!(
            host.daemon_status().await.unwrap().instance.as_ref(),
            Some(&first)
        );

        x.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let ExternalReply::Registered(caps) = fixtures::call(&host, R::RegisterClient).await else {
            panic!()
        };
        let id = caps.client_scope;
        assert!(matches!(
            fixtures::call(
                &host,
                R::BeginTurn {
                    client: id,
                    request_id: RequestId(1)
                }
            )
            .await,
            ExternalReply::Result(RequestState::Begun(_))
        ));
        let ExternalReply::Image { viewport, .. } =
            fixtures::call(&host, fixtures::observe(id)).await
        else {
            panic!()
        };
        let inputs = HeldGroup::Keys {
            keys: HeldKeys::One(["f2".into()]),
            modifier: None,
        };
        let request = fixtures::act(
            id,
            2,
            viewport.source,
            ExternalAction::Hold(HoldSpec {
                inputs,
                duration_ms: 1000.try_into().unwrap(),
            }),
        );
        let rss = stress::metrics::rss_kib(first.pid);
        let fds = fs::read_dir(format!("/proc/{}/fd", first.pid))
            .unwrap()
            .count();
        let active = host.clone();
        let mut job =
            tokio::spawn(async move { active.external().unwrap().request(request).await });
        let pressed = timeout(fixtures::WAIT, async {
            loop {
                let now = state();
                if now.0 != clean.0 {
                    assert_eq!(now.1, clean.1);
                    break now;
                }
                tokio::select! {
                    outcome=&mut job=>panic!("Hold ended before SIGKILL: {outcome:?}"),
                    _=tokio::task::yield_now()=>{}
                }
            }
        })
        .await
        .unwrap();
        process.start_kill().unwrap();
        assert_eq!(
            timeout(fixtures::WAIT, process.wait())
                .await
                .unwrap()
                .unwrap()
                .signal(),
            Some(libc::SIGKILL)
        );
        let (keys, mask) = state();
        let keys_down: u32 = keys.iter().map(|b| b.count_ones()).sum();
        let buttons = u16::from(mask) & 0x1f00;
        println!(
            "SIGKILL round={round} rss_kib={rss} fds={fds} before_cleanup_keys={keys_down} button_mask={buttons}"
        );
        // Record any residual state *before* an independent XTEST fallback.
        if (keys, mask) != clean {
            leaks += 1;
            assert_eq!((keys, mask), pressed);
            for code in 8u8..=255 {
                if keys[usize::from(code / 8)] & (1 << (code % 8)) != 0 {
                    x.xtest_fake_input(KEY_RELEASE_EVENT, code, 0, root, 0, 0, 0)
                        .unwrap()
                        .check()
                        .unwrap();
                }
            }
            if mask.contains(KeyButMask::BUTTON1) {
                x.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0)
                    .unwrap()
                    .check()
                    .unwrap();
            }
        }
        assert_eq!(state(), clean);
        let mut bytes = Vec::new();
        timeout(
            Duration::from_secs(1),
            process.stdout.take().unwrap().read_to_end(&mut bytes),
        )
        .await
        .expect("orphan retained daemon stdout")
        .unwrap();
        assert!(
            timeout(fixtures::WAIT, job)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(socket.symlink_metadata().unwrap().file_type().is_socket());
        for f in [&lock, &runtime] {
            f.try_lock().unwrap();
            f.unlock().unwrap();
        }
        let recovery = Wall::now();
        let (mut next, replacement, second) = start().await;
        assert_ne!(first.nonce, second.nonce);
        assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
        assert!(
            host.external()
                .unwrap()
                .request(R::RegisterClient)
                .await
                .is_err()
        );
        assert_eq!(
            replacement.status().await.unwrap().state,
            SessionState::Ready
        );
        println!(
            "SIGKILL round={round} recovered_ms={} stdout_eof=true",
            recovery.elapsed().as_millis()
        );
        assert_eq!(
            client.request(IpcRequest::Shutdown).await.unwrap(),
            IpcResponse::Accepted
        );
        assert!(
            timeout(fixtures::WAIT, next.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
    println!("SIGKILL rounds=5 fallback_required={leaks}");
    drop(x);
    timeout(fixtures::WAIT, server.wait())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn compound_stress_matrix() {
    use stress::metrics;
    if let Some(level) = metrics::worker() {
        return stress::matrix(&level).await;
    }
    let run = |level| metrics::child("compound_stress_matrix", level, Duration::from_secs(120));
    tokio::join!(run("warn"), run("trace"));
}
