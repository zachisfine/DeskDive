#[path = "control_support.rs"]
pub mod support;
#[cfg(target_os = "linux")]
#[path = "fixtures/xvfb.rs"]
mod xvfb;

use std::{sync::Arc, time::Duration};

use deskdive::{control::*, desktop::*, models::*, overlay::*};
use deskdive::{
    i18n::Locale,
    recording::{RecordingErrorCode, RecordingState, RecordingStatus},
};
use futures::future::BoxFuture;
use support::{Harness, Recorder, envelope, query_click as click};

async fn until(mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !done() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn annotation_sharing_is_opt_in_and_a_noop_surface_cannot_attest_a_still_notice() {
    use deskdive::config::UiSettings;
    assert!(!UiSettings::default().share_annotations);
    let ui: UiSettings = toml::from_str("share_annotations = true").unwrap();
    assert!(ui.share_annotations);
    assert!(!NoopOverlay::new().is_visible_surface());
}

#[cfg(unix)]
#[tokio::test]
async fn attached_hud_auto_reports_resident_visibility_even_with_local_headless_flag() {
    use deskdive::{
        config::AppConfig,
        daemon::{DaemonServer, spawn_ipc_server},
        i18n::{I18nCatalog, MsgKey},
        telemetry::JsonlLedger,
    };
    use std::process::Stdio;
    use tokio::{io::AsyncWriteExt, process::Command};

    for visible in [false, true] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = dir.path().join(".config/deskdive");
        std::fs::create_dir_all(&root).unwrap();
        let config = root.join("deskdive.toml");
        std::fs::write(&config, "version=1\n").unwrap();
        let app = AppConfig::from_file(&config).unwrap();
        let io = Arc::new(Harness::default());
        let overlay: Arc<dyn Overlay> = if visible {
            Arc::new(FakeOverlay::new())
        } else {
            Arc::new(NoopOverlay::new())
        };
        let control = io.start_with_overlay((&app).into(), overlay.clone()).await;
        let server = DaemonServer::new(
            control.clone(),
            overlay,
            &config,
            &app,
            JsonlLedger::new(root.join("logs")).unwrap(),
        )
        .unwrap();
        let task = spawn_ipc_server(root.join("run/deskdive.sock"), server.clone()).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_deskdive"));
        cmd.args(["--hud", "auto", "--locale", "de", "mcp"])
            .env("HOME", dir.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if visible {
            cmd.arg("--headless");
        }
        let mut client = cmd.spawn().unwrap();
        client.stdin.take().unwrap().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"session_status\"}}\n").await.unwrap();
        let output = tokio::time::timeout(Duration::from_secs(10), client.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
        assert!(output.status.success(), "{output:?}");
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let data = &response["result"]["structuredContent"];
        assert_eq!(
            data["session_id"],
            control.status().await.unwrap().session_id
        );
        assert_eq!(data["supervision"]["hud_visible"], visible, "{response}");
        assert_eq!(
            data["supervision"]["confirmation_available"], visible,
            "{response}"
        );
        let warning = I18nCatalog::new(Locale::De).text(MsgKey::HudAutoHidden);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            stderr.lines().any(|line| line == warning),
            !visible,
            "{stderr}"
        );
    }
}

#[tokio::test]
async fn guide_layer_retains_source_geometry_on_finish_repaint_and_append() {
    let overlay = FakeOverlay::with_options(HudOptions {
        scale: Some(1.),
        ..Default::default()
    });
    let source = Rect {
        x: -401,
        y: 180,
        width: 401,
        height: 301,
    };
    let normalized = NormalizedRect {
        top_left: NormPoint { x: 0.1, y: 0.2 },
        bottom_right: NormPoint { x: 0.6, y: 0.8 },
    };
    let resolved = normalized.resolve(source).unwrap();
    assert_eq!(
        resolved,
        OverlayShape::Box {
            bounds: Rect {
                x: -361,
                y: 240,
                width: 201,
                height: 181,
            },
        }
    );
    for invalid in [
        NormPoint { x: 0.1, y: 0.8 },
        NormPoint { x: 0.6, y: 0.2 },
        NormPoint { x: 1.1, y: 0.8 },
        NormPoint {
            x: f64::NAN,
            y: 0.8,
        },
    ] {
        assert!(
            NormalizedRect {
                bottom_right: invalid,
                ..normalized
            }
            .resolve(source)
            .is_err()
        );
    }
    let layer = Arc::new(AnnotationLayer {
        owner: AnnotationOwner::Client(deskdive::host::ClientId(uuid::Uuid::new_v4())),
        source_observation: Some(ObservationRef {
            surface_id: 1,
            observation_id: 17.try_into().unwrap(),
        }),
        source_bounds: source,
        topology_revision: Some(7),
        shapes: vec![
            resolved,
            OverlayShape::Circle {
                center: NormPoint { x: 0.8, y: 0.5 },
                radius_px: 12.,
            },
        ],
        lifecycle: AnnotationLifecycle::UntilCleared,
    });
    let mut context = HudContext {
        annotations: Some(layer.clone()),
        ..Default::default()
    };
    let mut scene = companion_scene(PillState::Running);
    scene.bounds = Rect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    overlay
        .present_hud(scene.clone(), context.clone())
        .await
        .unwrap();
    let marks = overlay.render().unwrap().unwrap().canvas;
    assert_eq!((marks.width(), marks.height()), (401, 301));
    assert!(marks.pixel(40, 150).unwrap().alpha() > 0);
    assert!(marks.pixel(240, 150).unwrap().alpha() > 0);
    assert!(marks.pixel(332, 150).unwrap().alpha() > 0);

    scene.pill = PillState::Ready;
    overlay
        .finish_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    overlay.set_locale(Locale::Ja);
    assert_eq!(overlay.scene().unwrap().bounds, source);
    assert_eq!(overlay.scene().unwrap().shapes, layer.shapes);
    assert_eq!(
        overlay.render().unwrap().unwrap().canvas.data(),
        marks.data()
    );

    scene.bounds = companion_scene(PillState::Ready).bounds;
    overlay
        .present_hud(scene.clone(), context.clone())
        .await
        .unwrap();
    assert_eq!(overlay.scene().unwrap().bounds, source);
    assert_eq!(
        overlay.render().unwrap().unwrap().canvas.data(),
        marks.data()
    );

    let legacy = OverlayShape::Box {
        bounds: Rect {
            x: -110,
            y: 400,
            width: 30,
            height: 40,
        },
    };
    Arc::make_mut(context.annotations.as_mut().unwrap())
        .shapes
        .push(legacy.clone());
    overlay.present_hud(scene.clone(), context).await.unwrap();
    let appended = overlay.scene().unwrap();
    assert_eq!(appended.bounds, source);
    assert_eq!(&appended.shapes[..2], layer.shapes.as_slice());
    assert_eq!(appended.shapes[2], legacy);
    let pixels = overlay.render().unwrap().unwrap().canvas;
    assert_eq!(pixels.pixel(40, 150), marks.pixel(40, 150));
    assert_eq!(pixels.pixel(332, 150), marks.pixel(332, 150));
    assert!(pixels.pixel(291, 240).unwrap().alpha() > 0);
    overlay
        .present_hud(scene, HudContext::default())
        .await
        .unwrap();
    assert!(overlay.scene().unwrap().shapes.is_empty());
    assert!(
        overlay
            .render()
            .unwrap()
            .unwrap()
            .canvas
            .pixels()
            .iter()
            .all(|p| p.alpha() == 0)
    );
}

#[tokio::test]
async fn scoped_guide_turn_keeps_annotations_after_finish_without_execution_grant() {
    use deskdive::{host::LocalHost, mcp::Dispatcher};
    use serde_json::{Value, json};

    let left = Rect {
        x: -401,
        y: 180,
        width: 401,
        height: 301,
    };
    let right = Rect {
        x: 0,
        y: 0,
        width: 601,
        height: 501,
    };
    let desktop = Arc::new(
        FakeDesktop::with_monitors(vec![
            MonitorInfo {
                id: "left".into(),
                bounds: left,
                primary: false,
                work_area: None,
                scale_factor: 1.,
            },
            MonitorInfo {
                id: "right".into(),
                bounds: right,
                primary: true,
                work_area: None,
                scale_factor: 1.,
            },
        ])
        .unwrap(),
    );
    let hud = Arc::new(Recorder::default());
    let control = hud.start_with(desktop.clone(), hud.io.clone()).await;
    control
        .set_execution_mode(ExecutionMode::Guide)
        .await
        .unwrap();
    let host = LocalHost::new(control.clone());
    let mcp = Dispatcher::new(&host);
    let call = async |id, name: &str, args: Value| {
        mcp.dispatch(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":args}}))
            .await
            .unwrap()
    };
    let begin = call(
        1,
        "desktop_act",
        json!({"request_id":"1","action":{"begin_turn":{}}}),
    )
    .await;
    let turn = begin["result"]["structuredContent"]["state"]["begun"]["turn_id"].clone();
    assert!(turn.is_string(), "{begin}");
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    let observe = call(
        2,
        "desktop_observe",
        json!({"monitor_id":"left","max_size":[80,60]}),
    )
    .await;
    assert_eq!(observe["result"]["isError"], false, "{observe}");
    let draw = call(
        3,
        "overlay_annotate",
        json!({"request_id":"2","shapes":[
            {"normalized_rect":{"top_left":{"x":0.1,"y":0.2},"bottom_right":{"x":0.6,"y":0.8}}},
            {"box":{"bounds":{"x":-110,"y":400,"width":30,"height":40}}},
            {"circle":{"center":{"x":0.8,"y":0.5},"radius_px":12.0}}
        ]}),
    )
    .await;
    assert_eq!(
        draw["result"]["structuredContent"]["status"], "executed",
        "{draw}"
    );
    let (scene, context) = hud.last();
    let original = context.annotations.unwrap();
    assert_eq!(scene.bounds, left);
    assert_eq!(original.source_bounds, left);
    assert!(matches!(original.owner, AnnotationOwner::Client(_)));
    assert!(original.source_observation.is_some());
    assert!(original.topology_revision.is_some());
    assert_eq!(original.lifecycle, AnnotationLifecycle::UntilCleared);
    assert_eq!(
        original.shapes[0],
        OverlayShape::Box {
            bounds: Rect {
                x: -361,
                y: 240,
                width: 201,
                height: 181
            }
        }
    );
    assert_eq!(
        original.shapes[1],
        OverlayShape::Box {
            bounds: Rect {
                x: -110,
                y: 400,
                width: 30,
                height: 40
            }
        }
    );
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    desktop.inject_physical(InputKind::Motion { dx: 100., dy: 100. });
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    let finish = call(
        4,
        "desktop_act",
        json!({"request_id":"3","action":{"finish":{"turn_id":turn}}}),
    )
    .await;
    assert_eq!(
        finish["result"]["structuredContent"]["state"], "completed",
        "{finish}"
    );
    assert_eq!(hud.last().0.pill, PillState::Ready);
    assert_eq!(hud.last().1.annotations.as_deref(), Some(original.as_ref()));
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    let observe = call(5, "desktop_observe", json!({"monitor_id":"right"})).await;
    assert_eq!(observe["result"]["isError"], false, "{observe}");
    control.set_muted(true).await.unwrap();
    assert_eq!(hud.last().0.bounds, left);
    assert_eq!(hud.last().1.annotations.as_deref(), Some(original.as_ref()));
    let append = call(
        6,
        "overlay_annotate",
        json!({"request_id":"4","shapes":[
            {"circle":{"center":{"x":0.5,"y":0.5},"radius_px":10.0}}
        ]}),
    )
    .await;
    assert_eq!(
        append["result"]["structuredContent"]["status"], "executed",
        "{append}"
    );
    let (scene, context) = hud.last();
    let appended = context.annotations.unwrap();
    assert_eq!(appended.owner, original.owner);
    assert_eq!(appended.topology_revision, original.topology_revision);
    assert_eq!(appended.shapes.len(), 4);
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    assert_eq!(&appended.shapes[..2], &original.shapes[..2]);
    assert_eq!(appended.source_bounds, scene.bounds);
    for (shape, expected) in appended.shapes[2..].iter().zip([(-81, 330), (300, 250)]) {
        let OverlayShape::Circle { center, .. } = shape else {
            panic!("{shape:?}")
        };
        assert_eq!(center.to_pixel(scene.bounds).unwrap(), expected);
    }
    let blocked = call(
        7,
        "desktop_act",
        json!({"request_id":"5","action":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
    )
    .await;
    assert_eq!(blocked["result"]["isError"], true, "{blocked}");
    assert!(submit(&control, Update::StillExport).await.is_err());
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    assert!(desktop.recorded().is_empty());
    assert!(hud.io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[tokio::test]
async fn accepted_editor_command_survives_annotations_and_retires_with_the_turn() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    control.begin_edit().await.unwrap();
    assert_eq!(hud.last().0.pill, PillState::Editing);
    hud.io
        .hud
        .push(OverlayEvent::SubmitCommand("check the inbox".into()));
    until(|| !hud.io.brains.lock().unwrap().is_empty()).await;
    let status = control.status().await.unwrap();
    let (scene, context) = hud.last();
    assert_eq!(scene.pill, PillState::Running);
    assert_eq!(context.command.as_deref(), Some("check the inbox"));
    assert_eq!(context.generation_id, status.generation_id);

    control
        .submit(
            envelope(&status),
            Update::Ready(Action::Circle {
                center: NormPoint { x: 0.1, y: 0.2 },
                radius_px: 10.,
            }),
        )
        .await
        .unwrap();
    let (scene, context) = hud.last();
    assert_eq!(scene.revision, status.scene_revision + 1);
    assert_eq!(scene.shapes.len(), 1);
    assert_eq!(context.command.as_deref(), Some("check the inbox"));
    hud.io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until(|| hud.last().0.pill == PillState::Ready).await;
    assert!(hud.last().1.command.is_none());
}

#[tokio::test]
async fn partials_only_replace_listening_text_and_only_the_final_reaches_the_brain() {
    let hud = Recorder::listening(false);
    let control = hud.start().await;
    let listening = control.status().await.unwrap();
    for text in ["scroll down", "", "open in"] {
        hud.recognition.push(Ok(SpeechEvent::Partial(text.into())));
    }
    until(|| hud.partials().len() == 3).await;
    assert_eq!(hud.partials(), ["scroll down", "", "open in"]);
    assert_eq!(control.status().await.unwrap(), listening);
    assert_eq!(hud.shown.lock().unwrap().len(), 1);
    assert!(hud.io.brains.lock().unwrap().is_empty());
    assert!(hud.io.applied.lock().unwrap().is_empty());

    hud.recognition
        .push(Ok(SpeechEvent::Final("open inbox".into())));
    until(|| hud.io.brain_inputs.lock().unwrap().len() == 2).await;
    assert_eq!(hud.last().1.command.as_deref(), Some("open inbox"));
    assert_eq!(hud.last().0.pill, PillState::Running);
    hud.recognition
        .push(Ok(SpeechEvent::Partial("ignored".into())));
    hud.recognition
        .push(Err(ModelError::Unavailable("mic".into())));
    // The microphone is dropped only after both preceding events were handled.
    let mic = hud.microphone.lock().unwrap().clone().unwrap();
    tokio::time::timeout(Duration::from_secs(2), mic.cancelled())
        .await
        .unwrap();
    assert_eq!(hud.partials(), ["scroll down", "", "open in", ""]);
    let inputs = hud.io.brain_inputs.lock().unwrap();
    assert!(
        matches!(inputs.as_slice(), [BrainInput::Text(text), BrainInput::Observation {..}] if text == "open inbox")
    );
}

#[tokio::test]
async fn instant_browser_chord_is_acknowledged_once_and_the_command_retires() {
    let hud = Arc::new(Recorder::default());
    let desktop = Arc::new(FakeDesktop::new());
    desktop.set_active_window(Some(WindowInfo {
        editable: None,
        id: "1".into(),
        title: "Inbox".into(),
        app: Some("Firefox".into()),
        bounds: None,
    }));
    let control = hud.start_with(desktop.clone(), hud.io.clone()).await;
    control.command("next tab".into()).await.unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert_eq!(
        desktop.recorded(),
        [Primitive::Key {
            chord: vec!["Ctrl".into(), "Tab".into()]
        }]
    );
    assert_eq!(desktop.observations().len(), 2);
    assert!(hud.io.brains.lock().unwrap().is_empty());
    assert!(hud.last().1.command.is_none());
    let cues = hud.cues.lock().unwrap();
    let badges: Vec<_> = cues
        .iter()
        .filter_map(|c| match &c.kind {
            HudCueKind::Shortcut(chord) => Some(chord.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(badges, ["Ctrl+Tab"]);
    assert!(cues.windows(2).all(|pair| pair[0].seq < pair[1].seq));
}

async fn submit(control: &ControlHandle, update: Update) -> Result<ResultMsg, ControlError> {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
}

struct VerifyFailure;

impl Verify for VerifyFailure {
    fn assess(&self, _: Ctx, _: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        Box::pin(async { Err(ModelError::Transport("offline".into())) })
    }
}

#[tokio::test]
async fn click_on_a_downscaled_frame_ripples_once_even_when_verification_fails() {
    let hud = Arc::new(Recorder::default());
    let control = hud
        .start_with(hud.io.clone(), Arc::new(VerifyFailure))
        .await;
    let bounds = Rect {
        x: -20,
        y: 10,
        width: 30,
        height: 25,
    };
    *hud.io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Target {
        observation_id: 1,
        point: NormPoint { x: 0.01, y: 0.02 },
        bounds: Some(bounds),
    }]);
    let outcome = submit(&control, click("inbox")).await;
    assert!(matches!(
        outcome,
        Ok(ResultMsg::AppliedUnverified { ref reason, .. }) if reason.contains("offline")
    ));
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert_eq!(hud.io.applied.lock().unwrap().len(), 1);
    assert_eq!(
        hud.io.captures.load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    let cues = hud.cues.lock().unwrap();
    let ripples: Vec<_> = cues
        .iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Click { at } => Some(at),
            _ => None,
        })
        .collect();
    assert_eq!(ripples, [(-14, 20)]);
    assert!(cues.iter().any(|cue| matches!(cue.kind,
        HudCueKind::Target(target) if target.bounds == Some(bounds) && target.point == (-14, 20))));
    let phases: Vec<_> = cues
        .iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Phase(phase) => Some(phase),
            _ => None,
        })
        .collect();
    assert_eq!(
        phases,
        [HudPhase::Locating, HudPhase::Clicking, HudPhase::Checking]
    );
    assert!(matches!(
        cues.last().unwrap().kind,
        HudCueKind::ActionFinished
    ));
}

#[tokio::test]
async fn stale_desktop_rejects_the_primitive_without_an_impact_cue() {
    let hud = Arc::new(Recorder::default());
    let desktop = Arc::new(FakeDesktop::new());
    let control = hud.start_with(desktop.clone(), hud.io.clone()).await;
    let mut monitors = control
        .observe(CaptureRequest::default())
        .await
        .unwrap()
        .monitors;
    monitors[0].bounds.width -= 1;
    desktop.set_monitors(monitors).unwrap();
    assert!(matches!(
        submit(&control, click("inbox")).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    assert!(desktop.recorded().is_empty());
    let cues = hud.cues.lock().unwrap();
    assert!(
        cues.iter()
            .any(|c| matches!(c.kind, HudCueKind::Phase(HudPhase::Clicking)))
    );
    assert!(
        !cues
            .iter()
            .any(|c| matches!(c.kind, HudCueKind::Click { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn sample_edges_preserve_trajectory_timing_and_only_clicks_ripple() {
    let start = NormPoint { x: 0., y: 0. };
    let end = NormPoint { x: 1., y: 1. };
    for drag in [false, true] {
        let hud = Arc::new(Recorder {
            io: Arc::new(Harness {
                capabilities: ModelCapabilities {
                    continuous_motor: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        });
        let control = hud.start().await;
        let dest = if drag { end } else { start };
        let row = |point, left, ms| TimedPointerState {
            offset: Duration::from_millis(ms),
            state: PointerState {
                point,
                left,
                right: false,
                scroll: 0,
            },
        };
        *hud.io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Samples {
            observation_id: 1,
            timed_pointer_states: vec![row(start, true, 0), row(dest, false, 75)],
        }]);
        let action = if drag {
            Update::Ready(Action::Drag {
                from: Target::Query("start".into()),
                to: Target::Query("end".into()),
            })
        } else {
            click("inbox")
        };
        let result = submit(&control, action).await.unwrap();
        assert!(
            matches!(result, ResultMsg::Verified(Evidence { observation_id: 2, elapsed, .. }) if elapsed == Duration::from_millis(75))
        );
        let button = MouseButton::Left;
        assert_eq!(
            *hud.io.applied.lock().unwrap(),
            [
                (1, Primitive::Move { point: start }),
                (1, Primitive::Press { button }),
                (1, Primitive::Move { point: dest }),
                (1, Primitive::Release { button }),
            ]
        );
        let cues = hud.cues.lock().unwrap();
        assert_eq!(
            cues.iter().any(|c| matches!(
                c.kind,
                HudCueKind::Drag {
                    from: (-20, 10),
                    to: (619, 489)
                }
            )),
            drag
        );
        assert_eq!(
            cues.iter()
                .filter(|c| matches!(c.kind, HudCueKind::Click { .. }))
                .count(),
            usize::from(!drag)
        );
        let phases: Vec<_> = cues
            .iter()
            .filter_map(|c| match c.kind {
                HudCueKind::Phase(phase) => Some(phase),
                _ => None,
            })
            .collect();
        let expected_act = if drag {
            HudPhase::Dragging
        } else {
            HudPhase::Clicking
        };
        assert!(phases.contains(&expected_act), "{phases:?}");
        assert_eq!(phases.last(), Some(&HudPhase::Checking), "{phases:?}");
    }
}

#[tokio::test]
async fn stop_preempts_action_feedback_and_rejects_stale_work() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    control.command("fill the form".into()).await.unwrap();
    let stale = envelope(&control.status().await.unwrap());
    let applying = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&applying, Update::Ready(Action::Text("slow".into()))).await },
        );
    until(|| hud.io.trace.lock().unwrap().contains(&"holding")).await;
    let before_stop = hud.cues.lock().unwrap().len();
    assert!(before_stop > 0);
    hud.io.trace.lock().unwrap().clear();
    control.stop().await.unwrap();
    {
        let log = hud.io.trace.lock().unwrap();
        assert_eq!(log.first(), Some(&"invalidate"));
        assert!(log.contains(&"release") && log.contains(&"flush"));
    }
    assert!(pending.await.unwrap().is_err());
    assert_eq!(hud.last().0.pill, PillState::Terminated);
    assert!(hud.last().1.command.is_none());
    assert!(matches!(
        control.submit(stale, click("inbox")).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    assert_eq!(hud.cues.lock().unwrap().len(), before_stop);
}

#[tokio::test]
async fn typing_and_printable_key_sequences_never_become_shortcut_badges() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    for action in [
        Action::Text("private text".into()),
        Action::Key {
            chord: vec!["a".into()],
        },
        Action::Key {
            chord: vec!["Shift".into(), "b".into()],
        },
        Action::Key {
            chord: vec!["Ctrl".into(), "c".into(), "d".into()],
        },
        Action::Key {
            chord: vec!["Ctrl".into(), "secret".into()],
        },
    ] {
        hud.io
            .pixel
            .fetch_add(37, std::sync::atomic::Ordering::Relaxed);
        let before = hud.cues.lock().unwrap().len();
        submit(&control, Update::Ready(action)).await.unwrap();
        let cues = hud.cues.lock().unwrap();
        assert!(matches!(
            &cues[before..],
            [
                HudCue {
                    kind: HudCueKind::Phase(HudPhase::Typing),
                    ..
                },
                HudCue {
                    kind: HudCueKind::ActionFinished,
                    ..
                },
            ]
        ));
    }
}

#[tokio::test]
async fn instant_speech_final_is_shown_once_and_clears_on_listening() {
    let hud = Recorder::listening(false);
    let _control = hud.start().await;
    hud.recognition
        .push(Ok(SpeechEvent::Partial("scroll".into())));
    hud.recognition
        .push(Ok(SpeechEvent::Final("scroll down".into())));
    until(|| hud.shown.lock().unwrap().len() >= 3).await;
    assert!(hud.io.brains.lock().unwrap().is_empty());
    assert_eq!(hud.io.applied.lock().unwrap().len(), 1);
    assert_eq!(hud.partials(), ["scroll", ""]);
    let shown = hud.shown.lock().unwrap();
    assert_eq!(shown[1].0.pill, PillState::Running);
    assert_eq!(shown[1].1.command.as_deref(), Some("scroll down"));
    assert_eq!(shown[2].0.pill, PillState::Listening);
    assert!(shown[2].1.command.is_none());
}

#[tokio::test]
async fn duplex_onset_has_no_transcript_and_the_final_owns_the_next_generation() {
    let hud = Recorder::listening(true);
    let control = hud.start().await;
    hud.recognition
        .push(Ok(SpeechEvent::Audio(vec![2048; 4800])));
    until(|| !hud.io.brains.lock().unwrap().is_empty()).await;
    let (scene, onset) = hud.last();
    assert_eq!(scene.pill, PillState::Running);
    assert!(onset.command.is_none());
    hud.recognition
        .push(Ok(SpeechEvent::Final("check the inbox".into())));
    until(|| hud.io.brains.lock().unwrap().len() == 2).await;
    let (_, accepted) = hud.last();
    assert_eq!(accepted.command.as_deref(), Some("check the inbox"));
    assert!(accepted.generation_id > onset.generation_id);
    let cues = hud.cues.lock().unwrap().clone();
    assert_eq!(cues.last().unwrap().generation_id, accepted.generation_id);
    assert!(cues.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    control.stop().await.unwrap();
    assert!(hud.last().1.command.is_none());
}

#[tokio::test]
async fn stopping_clears_an_active_transcript_before_queued_partials_can_replace_it() {
    let hud = Recorder::listening(false);
    let control = hud.start().await;
    hud.recognition
        .push(Ok(SpeechEvent::Partial("inbox".into())));
    until(|| !hud.cues.lock().unwrap().is_empty()).await;
    for _ in 0..512 {
        hud.recognition
            .push(Ok(SpeechEvent::Partial("queued".into())));
    }
    control.stop().await.unwrap();
    assert_eq!(hud.last().0.pill, PillState::Terminated);
    assert_eq!(hud.partials(), ["inbox", ""]);
    assert!(hud.io.brains.lock().unwrap().is_empty());
}

#[cfg(target_os = "linux")]
fn isolated_x11(test: &str) -> bool {
    const CHILD: &str = "DESKDIVE_XVFB_FEEDBACK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let (_display_lock, mut xvfb) = xvfb::command("152").unwrap();
        let result = xvfb
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env(CHILD, "1")
            .status();
        if matches!(&result,Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
            eprintln!("Skipping native feedback test because xvfb-run is unavailable.");
            return false;
        }
        assert!(result.unwrap().success());
        return false;
    }
    true
}

// Read the mapped surface on a private X server, without a fresh present()
// that could mask a missed Command::Panel or feedback redraw.
#[cfg(target_os = "linux")]
fn closed_pill() -> impl Fn() -> Vec<u8> {
    use x11rb::{
        connection::Connection,
        protocol::xproto::{ConnectionExt, ImageFormat},
    };
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let window = conn
        .query_tree(root)
        .unwrap()
        .reply()
        .unwrap()
        .children
        .into_iter()
        .find(|&id| conn.get_geometry(id).unwrap().reply().unwrap().height == 44)
        .unwrap();
    move || {
        let bounds = conn.get_geometry(window).unwrap().reply().unwrap();
        conn.get_image(
            ImageFormat::Z_PIXMAP,
            window,
            0,
            0,
            bounds.width,
            bounds.height,
            u32::MAX,
        )
        .unwrap()
        .reply()
        .unwrap()
        .data
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_guide_hover_clear_requires_the_actual_cursor_on_a_mark() {
    use x11rb::{connection::Connection, image::Image, protocol::xproto::ConnectionExt};
    if !isolated_x11("native_guide_hover_clear_requires_the_actual_cursor_on_a_mark") {
        return;
    }
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let warp = |x, y| {
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, x, y)
            .unwrap()
            .check()
            .unwrap();
    };
    let pixel = |x, y| {
        Image::get(&conn, root, x, y, 1, 1)
            .unwrap()
            .0
            .get_pixel(0, 0)
    };
    let overlay = NativeOverlay::with_options(HudOptions {
        scale: Some(1.),
        ..Default::default()
    })
    .unwrap();
    let scene = companion_scene(PillState::Ready);
    let source = Rect {
        x: 100,
        y: 200,
        width: 401,
        height: 301,
    };
    let point = (140, 350);
    let layer = Arc::new(AnnotationLayer {
        owner: AnnotationOwner::Session,
        source_observation: Some(ObservationRef {
            surface_id: 1,
            observation_id: 17.try_into().unwrap(),
        }),
        source_bounds: source,
        topology_revision: Some(7),
        shapes: vec![
            NormalizedRect {
                top_left: NormPoint { x: 0.1, y: 0.2 },
                bottom_right: NormPoint { x: 0.6, y: 0.8 },
            }
            .resolve(source)
            .unwrap(),
        ],
        lifecycle: AnnotationLifecycle::ClearOnHover,
    });
    assert_eq!(layer.hover_point(None, 7), None);
    assert_eq!(layer.hover_point(Some(point), 8), None);
    assert_eq!(layer.hover_point(Some((501, 350)), 7), None);
    assert_eq!(layer.hover_point(Some(point), 7), Some(point));
    assert_eq!(
        AnnotationLayer {
            lifecycle: AnnotationLifecycle::UntilCleared,
            ..(*layer).clone()
        }
        .hover_point(Some(point), 7),
        None
    );
    let mut context = HudContext {
        annotations: Some(layer),
        ..Default::default()
    };
    warp(50, 150);
    overlay
        .present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    let clean = pixel(140, 350);
    overlay
        .present_hud(scene.clone(), context.clone())
        .await
        .unwrap();
    let mark = pixel(140, 350);
    assert_ne!(mark, clean);
    overlay.feedback(HudCue {
        generation_id: 0,
        seq: 1,
        at: tokio::time::Instant::now(),
        kind: HudCueKind::Pointer { at: point },
    });
    overlay.clear_trusted(0).await.unwrap();
    assert_eq!(pixel(140, 350), mark);
    // Being inside the source display alone is not a hit on an annotation.
    warp(120, 220);
    overlay.clear_trusted(0).await.unwrap();
    assert_eq!(pixel(140, 350), mark);
    warp(240, 350);
    until(|| pixel(140, 350) == clean).await;
    warp(50, 150);
    overlay
        .finish_hud(scene.clone(), context.clone())
        .await
        .unwrap();
    overlay.set_locale(Locale::De);
    overlay.clear_trusted(0).await.unwrap();
    assert_eq!(pixel(140, 350), clean);
    Arc::make_mut(context.annotations.as_mut().unwrap())
        .shapes
        .push(OverlayShape::Box {
            bounds: Rect {
                x: 410,
                y: 400,
                width: 40,
                height: 40,
            },
        });
    let clean_append = pixel(410, 420);
    overlay.present_hud(scene, context).await.unwrap();
    assert_ne!(pixel(410, 420), clean_append);
    assert_eq!(pixel(140, 350), clean);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_hud_uses_selected_monitor_and_falls_back_when_it_disappears() {
    use clap::Parser;
    use deskdive::{cli::Cli, config::AppConfig};
    use x11rb::{
        connection::Connection,
        protocol::{
            randr::{self, ConnectionExt as _},
            xproto::{ConnectionExt as _, MapState},
        },
    };
    if !isolated_x11("native_hud_uses_selected_monitor_and_falls_back_when_it_disappears") {
        return;
    }
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = &conn.setup().roots[screen];
    let half = root.width_in_pixels / 2;
    let mut secondary = 0;
    for (id, x) in [("capture", 0), ("hud", half)] {
        let atom = conn
            .intern_atom(false, id.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        conn.randr_set_monitor(
            root.root,
            randr::MonitorInfo {
                name: atom,
                primary: false,
                automatic: false,
                x: x as i16,
                y: 0,
                width: half,
                height: root.height_in_pixels,
                width_in_millimeters: 160,
                height_in_millimeters: 200,
                outputs: vec![],
            },
        )
        .unwrap()
        .check()
        .unwrap();
        if id == "hud" {
            secondary = atom;
        }
    }
    let app = AppConfig::from_toml_str(
        "version=1\n[control]\nmonitor_id='capture'\n[ui]\nhud_monitor='hud'",
    )
    .unwrap();
    let cli = Cli::try_parse_from([
        "deskdive",
        "--hud-scale",
        "1",
        "--hud-anchor",
        "top-left",
        "mcp",
    ])
    .unwrap();
    let overlay = NativeOverlay::with_options(cli.hud_options(&app)).unwrap();
    let scene = companion_scene(PillState::Ready);
    overlay
        .present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    let pill = || {
        conn.query_tree(root.root)
            .unwrap()
            .reply()
            .unwrap()
            .children
            .into_iter()
            .filter_map(|id| {
                let geometry = conn.get_geometry(id).unwrap().reply().unwrap();
                let attrs = conn.get_window_attributes(id).unwrap().reply().unwrap();
                (geometry.height == 44 && attrs.map_state == MapState::VIEWABLE).then_some(geometry)
            })
            .next()
            .unwrap()
    };
    let actual = pill();
    assert!(actual.x >= half as i16 && actual.x as u16 + actual.width <= root.width_in_pixels);
    assert_eq!(
        ControlConfig::from(&app).capture.monitor_id.as_deref(),
        Some("capture")
    );
    conn.randr_delete_monitor(root.root, secondary)
        .unwrap()
        .check()
        .unwrap();
    overlay
        .present_hud(scene, HudContext::default())
        .await
        .unwrap();
    // The disappearing selected output must resolve to an enumerated fallback.
    let fallback = pill();
    assert!(fallback.x >= 0 && fallback.x as u16 + fallback.width <= root.width_in_pixels);
    assert!(fallback.x < half as i16);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_frame_tap_ack_attests_visible_badge_and_revokes_it() {
    use deskdive::{
        config::HudStyle,
        host::ClientId,
        surface::{ConnectionScope, LocalConnection, SurfaceBindingRef, local::ConnectionBinding},
        tray::TrayAvailability,
    };
    use x11rb::{connection::Connection, image::Image};
    if !isolated_x11("native_frame_tap_ack_attests_visible_badge_and_revokes_it") {
        return;
    }
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = &conn.setup().roots[screen];
    let badge = || {
        let image = Image::get(&conn, root.root, 0, 0, root.width_in_pixels, 100)
            .unwrap()
            .0;
        // Paused chrome also uses amber ink. Require the wide solid badge
        // background rather than a single amber pixel in a status glyph.
        (0..100).any(|y| {
            let mut run = 0;
            (0..root.width_in_pixels).any(|x| {
                run = if image.get_pixel(x, y) & 0xffffff == 0xffd394 {
                    run + 1
                } else {
                    0
                };
                run >= 30
            })
        })
    };
    let overlay = NativeOverlay::with_options(HudOptions {
        style: HudStyle::TrayOnly,
        scale: Some(1.),
        locale: Locale::En,
        ..Default::default()
    })
    .unwrap();
    overlay.set_tray_availability(TrayAvailability::Available);
    let scene = companion_scene(PillState::Ready);
    overlay
        .present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    assert!(!overlay.is_visible_surface());
    assert!(!badge());
    let binding = |id| {
        LocalConnection::new(ConnectionBinding {
            instance_id: uuid::Uuid::new_v4(),
            session_id: "test-session".into(),
            registration_id: ClientId(uuid::Uuid::new_v4()),
            surface: SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 1,
            },
            connection_id: id,
            scope: ConnectionScope::FrameTap,
        })
    };
    overlay.set_frame_tap(FrameTapState::Sharing).await.unwrap();
    assert!(overlay.is_visible_surface() && badge());
    overlay
        .finish_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    assert!(badge());
    overlay.set_frame_tap(FrameTapState::Revoked).await.unwrap();
    assert!(!overlay.is_visible_surface() && !badge());

    // Hidden capture cannot ACK a live badge, including after the restore.
    overlay.hide_for_capture().await.unwrap();
    assert!(overlay.set_frame_tap(FrameTapState::Sharing).await.is_err());
    overlay.restore_after_capture().await.unwrap();
    overlay
        .present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    assert!(!overlay.is_visible_surface() && !badge());
    // The daemon only binds a subscriber when the overlay is already visible.
    overlay.set_hud_style(HudStyle::Pill);
    overlay
        .present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    let connection = binding(1);
    overlay.bind_frame_tap(connection.clone());
    overlay.set_frame_tap(FrameTapState::Sharing).await.unwrap();
    assert!(badge() && connection.accepts(connection.binding()));
    overlay.set_frame_tap(FrameTapState::Revoked).await.unwrap();
    assert!(!badge() && !connection.accepts(connection.binding()));
    let review = ReviewPrompt {
        review_id: 1,
        presentation_id: 1,
        details: ReviewDetails::from_summary("Review"),
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
    };
    for (id, state) in [
        (2, PillState::Paused),
        (3, PillState::Reviewing(review)),
        (4, PillState::Terminated),
    ] {
        overlay
            .present_hud(scene.clone(), HudContext::default())
            .await
            .unwrap();
        let connection = binding(id);
        overlay.bind_frame_tap(connection.clone());
        overlay.set_frame_tap(FrameTapState::Sharing).await.unwrap();
        assert!(badge());
        overlay
            .present_hud(
                Scene {
                    pill: state,
                    ..scene.clone()
                },
                HudContext::default(),
            )
            .await
            .unwrap();
        assert!(!badge());
        assert!(!connection.accepts(connection.binding()));
        assert!(overlay.set_frame_tap(FrameTapState::Sharing).await.is_err());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_panel_updates_redraw_the_closed_pill_and_restore_tray_only() {
    use deskdive::{config::HudStyle, tray::TrayAvailability};
    if !isolated_x11("native_panel_updates_redraw_the_closed_pill_and_restore_tray_only") {
        return;
    }
    let overlay = NativeOverlay::with_options(HudOptions {
        scale: Some(1.),
        style: HudStyle::TrayOnly,
        ..Default::default()
    })
    .unwrap();
    // The first recording snapshot may precede the first session scene.
    overlay.set_tray_availability(TrayAvailability::Available);
    overlay.set_quick_panel(recording_panel(RecordingState::Recording, 0));
    overlay.clear_trusted(0).await.unwrap();
    let pixels = closed_pill();
    let first = pixels();
    overlay.set_quick_panel(panel::QuickPanel::default());
    overlay.clear_trusted(0).await.unwrap();
    assert_eq!(pixels().len(), 4);
    overlay.set_hud_style(HudStyle::Pill);
    overlay
        .present_hud(companion_scene(PillState::Ready), HudContext::default())
        .await
        .unwrap();
    let idle = pixels();
    overlay.set_quick_panel(recording_panel(RecordingState::Recording, 0));
    overlay.clear_trusted(0).await.unwrap();
    let rec = pixels();
    assert!(idle != rec);
    assert!(first == rec);
    overlay.set_quick_panel(recording_panel(RecordingState::Recording, 779));
    overlay.clear_trusted(0).await.unwrap();
    assert!(rec != pixels());
    overlay.set_quick_panel(panel::QuickPanel::default());
    overlay.clear_trusted(0).await.unwrap();
    assert!(idle == pixels());
    overlay.set_hud_style(HudStyle::TrayOnly);
    overlay.clear_trusted(0).await.unwrap();
    assert_eq!(pixels().len(), 4);
    overlay.set_quick_panel(recording_panel(RecordingState::Recording, 0));
    overlay.clear_trusted(0).await.unwrap();
    assert!(rec == pixels());
    overlay.set_quick_panel(panel::QuickPanel::default());
    overlay.clear_trusted(0).await.unwrap();
    assert_eq!(pixels().len(), 4);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_speech_preview_expands_once_and_clears_without_a_new_scene() {
    if !isolated_x11("native_speech_preview_expands_once_and_clears_without_a_new_scene") {
        return;
    }
    let overlay = NativeOverlay::with_options(HudOptions {
        scale: Some(1.),
        ..Default::default()
    })
    .unwrap();
    overlay
        .present_hud(companion_scene(PillState::Listening), HudContext::default())
        .await
        .unwrap();
    let pixels = closed_pill();
    let quiet = pixels();
    let partial = |seq, text: &str| {
        overlay.feedback(HudCue {
            generation_id: 0,
            seq,
            at: tokio::time::Instant::now(),
            kind: HudCueKind::Partial(text.into()),
        })
    };
    partial(1, "open\nthe inbox");
    until(|| pixels().len() == 448 * 44 * 4).await;
    overlay.clear_trusted(0).await.unwrap();
    let expanded = pixels();
    partial(2, "open the inbox");
    overlay.clear_trusted(0).await.unwrap();
    assert!(expanded == pixels());
    partial(3, "open the calendar");
    overlay.clear_trusted(0).await.unwrap();
    assert!(expanded != pixels());
    let mut panel = panel::QuickPanel::default();
    panel.settings.muted = true;
    overlay.set_quick_panel(panel);
    overlay.clear_trusted(0).await.unwrap();
    assert_eq!(pixels().len(), quiet.len());
    partial(4, "muted");
    overlay.set_quick_panel(panel::QuickPanel::default());
    overlay.clear_trusted(0).await.unwrap();
    assert!(quiet == pixels());
    partial(5, "latest");
    overlay.clear_trusted(0).await.unwrap();
    assert!(quiet != pixels());
    overlay.invalidate_feedback(0);
    partial(6, "retired");
    overlay.clear_trusted(0).await.unwrap();
    assert!(quiet == pixels());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_feedback_contention_does_not_starve_presentations() {
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };
    if !isolated_x11("native_feedback_contention_does_not_starve_presentations") {
        return;
    }
    let overlay = NativeOverlay::with_options(HudOptions {
        scale: Some(1.),
        ..Default::default()
    })
    .unwrap();
    let frame = |pill| Scene {
        revision: 4,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        },
        shapes: vec![],
        pill,
    };
    let context = |generation_id| HudContext {
        generation_id,
        ..Default::default()
    };
    overlay
        .present_hud(frame(PillState::Listening), context(1))
        .await
        .unwrap();
    let overlay = Arc::new(overlay);
    let pixels = closed_pill();
    let quiet = pixels();
    let start = Arc::new(Barrier::new(5));
    let done = Arc::new(AtomicBool::new(false));
    let count = Arc::new(AtomicU64::new(0));
    let mut producers = Vec::new();
    for _ in 0..4 {
        let (overlay, start, count, done) =
            (overlay.clone(), start.clone(), count.clone(), done.clone());
        producers.push(std::thread::spawn(move || {
            let send = || {
                let seq = count.fetch_add(1, Ordering::Relaxed);
                overlay.feedback(HudCue {
                    generation_id: 1,
                    seq,
                    at: tokio::time::Instant::now(),
                    kind: HudCueKind::Partial("live".into()),
                });
            };
            send();
            start.wait();
            while !done.load(Ordering::Acquire) {
                send();
            }
        }));
    }
    start.wait();
    until(|| pixels().len() == 448 * 44 * 4).await;
    overlay.clear_trusted(0).await.unwrap();
    let speaking = pixels();
    // Later writes from the producers have stale sequence numbers. A clear
    // lost to contention would leave the center mic stroke vermilion.
    overlay.feedback(HudCue {
        generation_id: 1,
        seq: u64::MAX,
        at: tokio::time::Instant::now(),
        kind: HudCueKind::Partial(String::new()),
    });
    overlay.clear_trusted(0).await.unwrap();
    let cleared = pixels();
    let before = count.load(Ordering::Relaxed);
    let ack = tokio::time::timeout(
        Duration::from_secs(2),
        overlay.present_hud(frame(PillState::Terminated), context(2)),
    )
    .await;
    let during = count.load(Ordering::Relaxed);
    done.store(true, Ordering::Release);
    for producer in producers {
        producer.join().unwrap();
    }
    ack.expect("presentation starved by active feedback producers")
        .unwrap();
    assert!(speaking != quiet);
    assert_eq!(speaking.len(), 448 * 44 * 4);
    assert!(cleared == quiet);
    assert!(
        during > before,
        "no feedback produced during the acknowledgement"
    );
    overlay.hide_for_capture().await.unwrap();
    overlay.restore_after_capture().await.unwrap();
}

#[tokio::test]
async fn trusted_preview_pins_ring_and_box_and_suppresses_model_marks() {
    let hud = FakeOverlay::new();
    let prompt = ReviewPrompt {
        review_id: 1,
        presentation_id: 9,
        details: deskdive::overlay::ReviewDetails::from_summary("Save"),
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
    };
    let scene = Scene {
        revision: 1,
        bounds: Rect {
            x: -300,
            y: 30,
            width: 640,
            height: 400,
        },
        pill: PillState::Reviewing(prompt.clone()),
        shapes: vec![OverlayShape::Box {
            bounds: Rect {
                x: 100,
                y: 100,
                width: 100,
                height: 100,
            },
        }],
    };
    let preview = ConfirmPreview::target(HudTarget {
        point: (-200, 180),
        bounds: Some(Rect {
            x: -250,
            y: 130,
            width: 100,
            height: 100,
        }),
    });
    hud.present_hud(
        scene.clone(),
        HudContext {
            presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                prompt,
                preview: Some(preview),
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let canvas = hud.render().unwrap().unwrap().canvas;
    for (x, y) in [(121, 150), (50, 150), (100, 100)] {
        let p = canvas.pixel(x, y).unwrap();
        assert_eq!(
            [p.red(), p.green(), p.blue(), p.alpha()],
            [217, 78, 40, 255]
        );
    }
    for (x, y) in [(100, 150), (400, 120)] {
        assert_eq!(canvas.pixel(x, y).unwrap().alpha(), 0);
    }
    hud.present(scene).await.unwrap();
    assert!(
        hud.render()
            .unwrap()
            .unwrap()
            .canvas
            .data()
            .iter()
            .all(|v| *v == 0)
    );
}

#[tokio::test]
async fn dry_run_draws_distinct_numbered_badges_and_a_label_without_confirm() {
    let hud = FakeOverlay::new();
    let scene = Scene {
        revision: 1,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 640,
            height: 400,
        },
        pill: PillState::Running,
        shapes: vec![],
    };
    let mut steps: Vec<_> = [100, 240, 380]
        .into_iter()
        .map(|x| {
            ConfirmPreview::target(HudTarget {
                point: (x, 200),
                bounds: None,
            })
        })
        .collect();
    for (step, ordinal) in steps.iter_mut().zip([1, 3, 4]) {
        step.step_index = std::num::NonZeroUsize::new(ordinal);
    }
    let mut drag = ConfirmPreview::drag((420, 300), (550, 300));
    drag.step_index = std::num::NonZeroUsize::new(6);
    drag.label = Some("Move".into());
    steps.push(drag);
    hud.present_dry_run(scene, HudContext::default(), steps)
        .await
        .unwrap();
    let HudPresentation::DryRun(actual) = hud.presentation() else {
        panic!()
    };
    assert_eq!(
        actual
            .iter()
            .map(|s| s.step_index.unwrap().get())
            .collect::<Vec<_>>(),
        [1, 3, 4, 6]
    );
    let frame = hud.render().unwrap().unwrap();
    let connector = (130..210)
        .filter(|&x| frame.canvas.pixel(x, 200).unwrap().red() > 80)
        .count();
    assert!((25..65).contains(&connector));
    assert!(frame.layout.confirm.is_none() && frame.layout.cancel.is_none());
    let canvas = frame.canvas;
    let mut digits = std::collections::HashSet::new();
    for x in [100, 240, 380] {
        assert_eq!(canvas.pixel(x + 21, 200).unwrap().red(), 217);
        let mut mask = vec![];
        for y in 145..175 {
            for col in x - 14..x + 14 {
                mask.push(canvas.pixel(col, y).unwrap().green() > 180);
            }
        }
        assert!(mask.contains(&true));
        assert!(digits.insert(mask));
    }
    assert!((246..274).any(|y| (550..590).any(|x| canvas.pixel(x, y).unwrap().green() > 180)));
    for (x, y) in [(480, 300), (536, 308), (571, 300)] {
        assert_eq!(canvas.pixel(x, y).unwrap().red(), 217);
    }
}

#[tokio::test]
async fn agent_permission_paints_only_offered_actions_and_dismisses_cleanly() {
    use deskdive::daemon::{AgentPermissionDecision, AgentPermissionRequest, JobRef};
    use futures::{FutureExt, StreamExt};
    let hud = FakeOverlay::new();
    let mut events = hud.events();
    let scene = Scene {
        revision: 1,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 280,
            height: 400,
        },
        pill: PillState::Running,
        shapes: vec![],
    };
    let mut request = AgentPermissionRequest {
        job_ref: JobRef(uuid::Uuid::new_v4()),
        request_id: "req".into(),
        title: "Run tests".into(),
        allow_once: Some("once".into()),
        reject_once: None,
    };
    for presentation_id in [1, 2] {
        let card = TrustedPresentation::AgentPermission {
            presentation_id,
            uplink_name: "codex".into(),
            request: request.clone(),
        };
        hud.present_trusted(scene.clone(), HudContext::default(), card)
            .await
            .unwrap();
        assert!(
            hud.present_dry_run(scene.clone(), HudContext::default(), vec![])
                .await
                .is_err()
        );
        let frame = hud.render().unwrap().unwrap();
        let click_button = |r: Rect, decision| {
            let x = r.x + r.width as i32 / 2;
            let y = r.y + r.height as i32 / 2;
            assert_eq!(frame.pill.pixel(x as u32, y as u32).unwrap().alpha(), 255);
            hud.click(x, y);
            OverlayEvent::AgentPermissionDecided {
                presentation_id,
                decision,
            }
        };
        assert_eq!(frame.layout.confirm.is_some(), presentation_id == 1);
        if let Some(allow) = frame.layout.confirm {
            let expected = click_button(
                allow,
                AgentPermissionDecision::AllowOnce {
                    option_id: "once".into(),
                },
            );
            assert_eq!(
                events.next().now_or_never().unwrap().unwrap().unwrap(),
                expected
            );
        }
        let expected = click_button(
            frame.layout.cancel.unwrap(),
            AgentPermissionDecision::Cancelled,
        );
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            expected
        );
        hud.present(scene.clone()).await.unwrap();
        assert!(hud.active_trusted().is_none());
        request.allow_once = None;
    }
}

#[test]
fn overlay_edge_grip_tracks_all_six_docks_at_fractional_dpi() {
    use deskdive::config::HudAnchor::*;
    let host = Rect {
        x: -1440,
        y: 60,
        width: 1440,
        height: 900,
    };
    for anchor in [
        TopLeft,
        MiddleLeft,
        BottomLeft,
        TopRight,
        MiddleRight,
        BottomRight,
    ] {
        for scale in [1., 1.5, 2.] {
            let open = companion::CompanionGeometry::docked(host, anchor, scale, 0.);
            assert_eq!(open.interactive_region, open.sprite_bounds);
            assert_eq!(open.surface_bounds.width, (96. * scale) as u32);
            assert_eq!(open.sprite_bounds.width, (56. * scale) as u32);
            let grip =
                companion::CompanionGeometry::docked(host, anchor, scale, 1.).interactive_region;
            assert_eq!(grip.width, (18. * scale) as u32);
            assert!(grip.x == host.x || grip.x + grip.width as i32 == 0);
            assert_eq!(grip.y, open.sprite_bounds.y);
        }
    }
}

fn companion_scene(pill: PillState) -> Scene {
    Scene {
        revision: 1,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 960,
            height: 600,
        },
        shapes: vec![],
        pill,
    }
}

#[tokio::test(start_paused = true)]
async fn overlay_companion_opens_without_resume_and_yields_to_trusted_cards() {
    use deskdive::{config::HudStyle, tray::TrayAvailability};
    use futures::{FutureExt, StreamExt};
    let overlay = FakeOverlay::with_options(HudOptions {
        style: HudStyle::Companion,
        ..Default::default()
    });
    let mut events = overlay.events();
    let mut actions = overlay.panel_actions();
    let paused = companion_scene(PillState::Paused);
    overlay
        .present_hud(paused.clone(), HudContext::default())
        .await
        .unwrap();
    overlay.set_hud_style(HudStyle::TrayOnly);
    overlay.set_tray_availability(TrayAvailability::Available);
    assert!(
        overlay
            .render()
            .unwrap()
            .unwrap()
            .pill
            .pixels()
            .iter()
            .all(|p| p.alpha() == 0)
    );
    overlay.set_tray_availability(TrayAvailability::Unavailable);
    let frame = overlay.render().unwrap().unwrap();
    assert_eq!(frame.pill.width(), 96);
    assert_eq!(
        frame.layout.hit_test(
            &PillState::Paused,
            48,
            48,
            tokio::time::Instant::now(),
            InputSource::Physical
        ),
        None
    );
    overlay.click(2, 2);
    assert!(!overlay.panel_open());
    overlay.click(48, 48);
    assert!(overlay.panel_open());
    assert!(events.next().now_or_never().is_none());
    assert!(actions.next().now_or_never().is_none());
    overlay.render().unwrap();
    gesture(&overlay, panel::PanelTarget::Action(PanelAction::Resume));
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::Resume))
    );
    assert!(!overlay.panel_open());
    for card in [
        TrustedPresentation::DesktopReview {
            prompt: ReviewPrompt {
                review_id: 8,
                presentation_id: 7,
                details: deskdive::overlay::ReviewDetails::from_summary("Review"),
                deadline: tokio::time::Instant::now() + Duration::from_secs(60),
            },
            preview: None,
        },
        TrustedPresentation::AgentPermission {
            presentation_id: 9,
            uplink_name: "codex".into(),
            request: deskdive::daemon::AgentPermissionRequest {
                job_ref: deskdive::daemon::JobRef(uuid::Uuid::new_v4()),
                request_id: "request".into(),
                title: "Read".into(),
                allow_once: Some("yes".into()),
                reject_once: None,
            },
        },
    ] {
        overlay.click(48, 48);
        assert!(overlay.panel_open());
        overlay
            .present_trusted(paused.clone(), HudContext::default(), card)
            .await
            .unwrap();
        assert!(!overlay.panel_open());
        assert!(overlay.panel_targets().is_empty());
        assert!(actions.next().now_or_never().is_none());
        overlay
            .present_hud(paused.clone(), HudContext::default())
            .await
            .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn overlay_done_requires_a_verified_completion_and_returns_to_still_idle() {
    let overlay = FakeOverlay::with_options(HudOptions {
        style: deskdive::config::HudStyle::Companion,
        ..Default::default()
    });
    overlay
        .present_hud(companion_scene(PillState::Ready), HudContext::default())
        .await
        .unwrap();
    let frame = || overlay.render().unwrap().unwrap().pill;
    let idle = frame();
    let colors = |image: &tiny_skia::Pixmap, rgb: [u8; 3]| {
        image
            .pixels()
            .iter()
            .any(|p| [p.red(), p.green(), p.blue()] == rgb && p.alpha() == 255)
    };
    for rgb in [[217, 78, 40], [32, 34, 38], [20, 21, 24], [244, 241, 234]] {
        assert!(colors(&idle, rgb));
    }
    for outcome in [
        CommandOutcome::AppliedUnverified,
        CommandOutcome::Planned,
        CommandOutcome::Failed,
        CommandOutcome::Cancelled,
        CommandOutcome::Stopped,
    ] {
        overlay.set_companion_outcome(outcome);
        assert_eq!(frame().data(), idle.data());
    }
    overlay.set_companion_outcome(CommandOutcome::Completed);
    assert!(colors(&frame(), [125, 211, 252]));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(frame().data(), idle.data());
}

#[tokio::test(start_paused = true)]
async fn overlay_custom_art_cannot_change_trusted_decisions() {
    use companion::{SkinCatalog, SkinLoadOutcome};
    use futures::{FutureExt, StreamExt};
    let dir = tempfile::tempdir().unwrap();
    let mut pack = SkinCatalog::new(dir.path()).unwrap();
    let id = "reef".parse().unwrap();
    let manifest = pack.manifest_path(&id);
    std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    std::fs::write(&manifest, "[states]\nconfirm='avatar.png'").unwrap();
    image::RgbaImage::from_pixel(256, 256, image::Rgba([255, 0, 255, 255]))
        .save(manifest.with_file_name("avatar.png"))
        .unwrap();
    assert_eq!(pack.load(&id), SkinLoadOutcome::Selected);
    let custom = FakeOverlay::with_skin_catalog(pack);
    let builtin = FakeOverlay::new();
    let mut events = custom.events();
    let prompt = ReviewPrompt {
        review_id: 42,
        presentation_id: 41,
        details: deskdive::overlay::ReviewDetails::from_summary("Review this action"),
        deadline: tokio::time::Instant::now() + Duration::from_secs(30),
    };
    for hud in [&builtin, &custom] {
        hud.present_trusted(
            companion_scene(PillState::Ready),
            HudContext::default(),
            TrustedPresentation::DesktopReview {
                prompt: prompt.clone(),
                preview: None,
            },
        )
        .await
        .unwrap();
    }
    let base = builtin.render().unwrap().unwrap();
    let frame = custom.render().unwrap().unwrap();
    assert!(base.pill.data() == frame.pill.data());
    assert!((15..46).any(|y| (18..66).any(|x| frame.pill.pixel(x, y).unwrap().green() > 190)));
    custom.click(40, 38);
    assert!(events.next().now_or_never().is_none());
    for (button, expected) in [
        (
            frame.layout.confirm,
            OverlayEvent::ConfirmClicked(ReviewActivation {
                review_id: 42,
                presentation_id: 41,
                verified_origin: true,
            }),
        ),
        (frame.layout.cancel, OverlayEvent::CancelClicked(42)),
        (frame.layout.stop, OverlayEvent::StopClicked),
    ] {
        let b = button.unwrap();
        custom.click(b.x + (b.width / 2) as i32, b.y + (b.height / 2) as i32);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            expected
        );
    }
}

#[tokio::test(start_paused = true)]
async fn overlay_localized_decision_regions_scale_with_the_display() {
    use deskdive::i18n::Locale;
    for scale in [1., 1.5, 2.] {
        let mut widths = std::collections::BTreeSet::new();
        for locale in Locale::ALL {
            let hud = FakeOverlay::with_options(HudOptions {
                scale: Some(scale),
                locale,
                ..Default::default()
            });
            let scene = companion_scene(PillState::Running);
            let card = TrustedPresentation::AgentPermission {
                presentation_id: 3,
                uplink_name: "codex".into(),
                request: deskdive::daemon::AgentPermissionRequest {
                    job_ref: deskdive::daemon::JobRef(uuid::Uuid::new_v4()),
                    request_id: "request".into(),
                    title: "保存当前文档 · Guardar el documento actual".into(),
                    allow_once: Some("once".into()),
                    reject_once: None,
                },
            };
            hud.present_trusted(scene, HudContext::default(), card)
                .await
                .unwrap();
            let layout = hud.render().unwrap().unwrap().layout;
            let allow = layout.confirm.unwrap();
            widths.insert(allow.width);
            let deny = layout.cancel.unwrap();
            assert!(
                deny.x + deny.width as i32 <= allow.x || deny.y + deny.height as i32 <= allow.y
            );
            for b in [allow, deny, layout.stop.unwrap()] {
                assert!(b.x >= 0 && b.x + b.width as i32 <= layout.bounds.width as i32);
                assert!(b.y >= 0 && b.y + b.height as i32 <= layout.bounds.height as i32);
            }
        }
        assert!(widths.len() > 1);
    }
}

#[tokio::test]
async fn pill_gestures_toggle_once_or_snap_and_keep_the_acknowledged_anchor() {
    use deskdive::config::HudAnchor;
    use futures::{FutureExt, StreamExt};
    let hud = FakeOverlay::with_options(HudOptions {
        scale: Some(1.5),
        ..Default::default()
    });
    let mut actions = hud.panel_actions();
    let mut events = hud.events();
    let mut scene = companion_scene(PillState::Ready);
    scene.bounds.x = -960;
    hud.present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    let initial = hud.render().unwrap().unwrap().layout;
    let (x, y) = (initial.bounds.x + 66, initial.bounds.y + 33);
    hud.press(x, y);
    hud.motion(x + 7, y);
    assert!(!hud.panel_open());
    hud.release(x + 7, y);
    assert!(hud.panel_open());
    assert!(actions.next().now_or_never().is_none());
    hud.render().unwrap();
    let targets = hud.panel_targets();
    assert!(!targets.is_empty());
    hud.press(x, y);
    hud.cancel_drag();
    assert_eq!(hud.panel_targets(), targets);
    hud.click(66, 33);
    assert!(!hud.panel_open());

    hud.press(x, y);
    hud.motion(x + 8, y);
    assert_eq!(
        hud.render().unwrap().unwrap().layout.bounds.x,
        initial.bounds.x + 8
    );
    hud.motion(-1000, 620);
    let moved = hud.render().unwrap().unwrap().layout;
    assert_eq!(moved.bounds.x, -960);
    assert_eq!(moved.bounds.y + moved.bounds.height as i32, 600);
    assert_eq!(moved.stop, initial.stop);
    hud.release(-1000, 620);
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::SetHudAnchor(HudAnchor::BottomLeft)))
    );
    assert!(actions.next().now_or_never().is_none());
    assert!(events.next().now_or_never().is_none());
    assert!(!hud.panel_open());

    hud.set_hud_anchor(HudAnchor::MiddleRight);
    hud.present_hud(scene, HudContext::default()).await.unwrap();
    let docked = hud.render().unwrap().unwrap().layout.bounds;
    assert_eq!(docked.x + docked.width as i32, 0);
    assert_eq!(docked.y + docked.height as i32 / 2, 300);
}

#[tokio::test]
async fn pill_stop_stays_live_at_all_six_fractional_scale_docks() {
    use deskdive::config::HudAnchor::*;
    use futures::{FutureExt, StreamExt};
    let hud = FakeOverlay::with_options(HudOptions {
        scale: Some(1.5),
        ..Default::default()
    });
    let mut actions = hud.panel_actions();
    let mut events = hud.events();
    let mut scene = companion_scene(PillState::Paused);
    scene.bounds.x = -960;
    hud.present_hud(scene, HudContext::default()).await.unwrap();
    let mut face = hud.render().unwrap().unwrap().layout;
    let stop = face.stop.unwrap();
    let right = -(face.bounds.width as i32);
    for (anchor, x, y, left, top) in [
        (TopLeft, -900, 30, -960, 18),
        (TopRight, -40, 30, right, 18),
        (MiddleLeft, -900, 300, -960, 267),
        (MiddleRight, -40, 300, right, 267),
        (BottomLeft, -900, 590, -960, 534),
        (BottomRight, -40, 590, right, 534),
    ] {
        hud.press(face.bounds.x + 66, face.bounds.y + 33);
        hud.motion(x, y);
        hud.release(x, y);
        assert_eq!(
            actions.next().now_or_never(),
            Some(Some(PanelAction::SetHudAnchor(anchor)))
        );
        hud.set_hud_anchor(anchor);
        face = hud.render().unwrap().unwrap().layout;
        assert_eq!((face.bounds.x, face.bounds.y), (left, top));
        assert_eq!(face.stop, Some(stop));
        assert!(face.resume.is_some() && !hud.panel_open());
        hud.press(left + stop.x + 5, top + stop.y + 5);
        hud.release(-480, 300);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::StopClicked
        );
        assert!(actions.next().now_or_never().is_none());
        assert!(events.next().now_or_never().is_none());
    }
}

#[tokio::test]
async fn pill_cancellation_stop_and_acp_takeover_discard_the_pending_release() {
    use deskdive::daemon::{AgentPermissionDecision, AgentPermissionRequest, JobRef};
    use futures::{FutureExt, StreamExt};
    let hud = FakeOverlay::new();
    let mut actions = hud.panel_actions();
    let mut events = hud.events();
    let scene = companion_scene(PillState::Running);
    hud.present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    let initial = hud.render().unwrap().unwrap().layout;
    let start = || {
        hud.press(initial.bounds.x + 44, initial.bounds.y + 22);
        hud.motion(30, 540);
        let moved = hud.render().unwrap().unwrap().layout;
        assert_ne!(moved.bounds, initial.bounds);
        moved
    };
    for cancel in [FakeOverlay::cancel_drag, FakeOverlay::focus_lost] {
        start();
        cancel(&hud);
        hud.release(30, 540);
        assert_eq!(hud.render().unwrap().unwrap().layout.bounds, initial.bounds);
    }
    let moved = start();
    let stop = moved.stop.unwrap();
    hud.press(moved.bounds.x + stop.x + 10, moved.bounds.y + stop.y + 10);
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    hud.release(30, 540);

    start();
    let card = TrustedPresentation::AgentPermission {
        presentation_id: 9,
        uplink_name: "codex".into(),
        request: AgentPermissionRequest {
            job_ref: JobRef(uuid::Uuid::new_v4()),
            request_id: "req".into(),
            title: "Run tests".into(),
            allow_once: Some("once".into()),
            reject_once: None,
        },
    };
    hud.present_trusted(scene, HudContext::default(), card.clone())
        .await
        .unwrap();
    let review = hud.render().unwrap().unwrap().layout;
    let allow = review.confirm.unwrap();
    hud.release(
        review.bounds.x + allow.x + 10,
        review.bounds.y + allow.y + 10,
    );
    hud.press(review.bounds.x + 44, review.bounds.y + 22);
    hud.motion(30, 540);
    hud.release(30, 540);
    assert_eq!(hud.active_trusted(), Some(card));
    assert_eq!(hud.render().unwrap().unwrap().layout.bounds, review.bounds);
    assert!(!hud.panel_open());
    assert!(events.next().now_or_never().is_none());
    assert!(actions.next().now_or_never().is_none());
    hud.click(allow.x + 10, allow.y + 10);
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::AgentPermissionDecided {
            presentation_id: 9,
            decision: AgentPermissionDecision::AllowOnce {
                option_id: "once".into()
            },
        }
    );
}

#[tokio::test]
async fn live_pill_reflows_in_place_and_body_opens_without_editing() {
    use deskdive::i18n::Locale;
    use futures::{FutureExt, StreamExt};
    let hud = FakeOverlay::new();
    let mut events = hud.events();
    hud.present_hud(companion_scene(PillState::Listening), HudContext::default())
        .await
        .unwrap();
    let initial = hud.render().unwrap().unwrap().pill;
    hud.set_locale(Locale::ZhCn);
    let frame = hud.render().unwrap().unwrap();
    assert!(
        initial.data() != frame.pill.data(),
        "live locale was ignored"
    );
    assert_eq!(frame.pill.height(), 44);
    assert!(frame.pill.width() < 320);
    assert_eq!(frame.pill.pixel(0, 0).unwrap().alpha(), 0);
    let edge = frame.pill.pixel(frame.pill.width() / 2, 0).unwrap();
    assert_eq!(
        [edge.red(), edge.green(), edge.blue(), edge.alpha()],
        [116, 116, 119, 255]
    );
    let inside = frame.pill.pixel(32, 10).unwrap();
    assert_eq!(
        [inside.red(), inside.green(), inside.blue(), inside.alpha()],
        [19, 20, 23, 240]
    );
    hud.click(0, 0);
    assert!(!hud.panel_open());
    hud.click(44, 22);
    assert!(hud.panel_open());
    assert!(events.next().now_or_never().is_none());
    hud.click(44, 22);
    assert!(!hud.panel_open());
    let edit = frame.layout.editor.unwrap();
    hud.click(edit.x + 16, edit.y + 16);
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::BeginEdit
    );
}

fn gesture(overlay: &FakeOverlay, target: panel::PanelTarget) {
    let targets = overlay.panel_targets();
    let (r, _) = targets
        .iter()
        .find(|(_, t)| *t == target)
        .unwrap_or_else(|| panic!("missing {target:?}: {targets:?}"));
    overlay.click_panel(r.x + r.width as i32 / 2, r.y + r.height as i32 / 2);
}

fn recording_panel(state: RecordingState, seconds: u64) -> panel::QuickPanel {
    panel::QuickPanel {
        recording: RecordingStatus {
            state,
            elapsed_secs: Some(seconds),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn ink(p: &tiny_skia::Pixmap, x: u32, y: u32) -> [u8; 4] {
    let c = p.pixel(x, y).unwrap();
    [c.red(), c.green(), c.blue(), c.alpha()]
}

#[tokio::test]
async fn frame_tap_badge_is_localized_and_offscreen_rendering_cannot_ack_sharing() {
    use deskdive::{
        config::FrameTapSettings,
        i18n::{I18nCatalog, MsgKey},
    };
    assert!(!FrameTapSettings::default().enabled);
    assert!(!HudContext::default().sharing());
    let overlay = FakeOverlay::with_options(HudOptions {
        scale: Some(1.),
        ..Default::default()
    });
    let scene = companion_scene(PillState::Ready);
    assert!(
        NoopOverlay::new()
            .set_frame_tap(FrameTapState::Sharing)
            .await
            .is_err()
    );
    let amber = |p: &tiny_skia::Pixmap| {
        p.pixels()
            .iter()
            .any(|c| [c.red(), c.green(), c.blue()] == [255, 211, 148])
    };
    let mut glyphs = Vec::new();
    for (locale, expected) in Locale::ALL.into_iter().zip([
        "LIVE", "实时", "共有", "공유", "VIVO", "VIVO", "ЭФИР", "LIVE",
    ]) {
        assert_eq!(
            I18nCatalog::new(locale).text(MsgKey::FrameTapLiveBadge),
            expected
        );
        overlay.set_locale(locale);
        overlay
            .present_hud(scene.clone(), HudContext::default())
            .await
            .unwrap();
        let quiet = overlay.render().unwrap().unwrap();
        assert!(!amber(&quiet.pill));
        assert!(overlay.set_frame_tap(FrameTapState::Sharing).await.is_err());
        assert_eq!(
            overlay.render().unwrap().unwrap().pill.data(),
            quiet.pill.data()
        );
        overlay
            .present_hud(
                scene.clone(),
                HudContext {
                    frame_tap: FrameTapState::Sharing,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let live = overlay.render().unwrap().unwrap();
        assert!(amber(&live.pill), "{locale:?}");
        assert_eq!(live.pill.height(), quiet.pill.height());
        assert_eq!(live.layout.stop, quiet.layout.stop);
        assert_eq!(live.canvas.data(), quiet.canvas.data());
        // Only the badge region is compared, so a localized status line cannot
        // accidentally satisfy the glyph assertion.
        let mut glyph = Vec::new();
        for y in live.pill.height() - 21..live.pill.height() - 5 {
            for x in 14..62 {
                glyph.push(ink(&live.pill, x, y));
            }
        }
        // Accept anti-aliased dark ink over the amber badge across platform font rasterizers.
        assert!(
            glyph.iter().any(|c| c[0] < 120 && c[1] < 120 && c[2] < 120),
            "{locale:?}"
        );
        glyphs.push(glyph);
        overlay.set_frame_tap(FrameTapState::Revoked).await.unwrap();
        assert_eq!(
            overlay.render().unwrap().unwrap().pill.data(),
            quiet.pill.data()
        );
        for state in [
            FrameTapState::Disabled,
            FrameTapState::Available,
            FrameTapState::Revoked,
        ] {
            overlay
                .present_hud(
                    scene.clone(),
                    HudContext {
                        frame_tap: state,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                overlay.render().unwrap().unwrap().pill.data(),
                quiet.pill.data()
            );
        }
    }
    assert_ne!(glyphs[0], glyphs[4]); // LIVE and VIVO
    assert_eq!(glyphs[4], glyphs[5]); // Spanish and Portuguese have the same badge
}

#[tokio::test(start_paused = true)]
async fn steady_recording_keeps_the_closed_pill_and_stop_fixed_even_at_an_hour() {
    let hud = FakeOverlay::new();
    let scene = companion_scene(PillState::Ready);
    hud.present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    let render = || hud.render().unwrap().unwrap();
    let off = render();
    assert_eq!(
        off.layout.bounds,
        PillLayout::new(&scene, scene.bounds).bounds
    );
    hud.set_quick_panel(recording_panel(RecordingState::Recording, 0));
    let start = render();
    assert!(!hud.panel_open());
    assert_eq!(ink(&start.pill, 21, 31), [217, 78, 40, 255]);
    assert!(start.canvas.data() == off.canvas.data());
    tokio::time::advance(Duration::from_millis(600)).await;
    assert!(render().pill.data() == start.pill.data());
    for seconds in [779, 3600, 36_000] {
        hud.set_quick_panel(recording_panel(RecordingState::Recording, seconds));
        let tick = render();
        assert_eq!(start.layout.bounds, tick.layout.bounds);
        assert_eq!(
            off.layout.bounds.x + off.layout.stop.unwrap().x,
            tick.layout.bounds.x + tick.layout.stop.unwrap().x
        );
        assert!(tick.pill.data() != start.pill.data());
        let edit = off.layout.editor.unwrap();
        for y in 0..tick.pill.height() {
            for x in edit.x as u32..tick.pill.width() {
                assert_eq!(ink(&tick.pill, x, y), ink(&off.pill, x, y));
            }
        }
    }
    hud.set_quick_panel(recording_panel(RecordingState::ProtectedPaused, 779));
    let paused = render();
    assert_eq!(paused.layout.bounds, start.layout.bounds);
    assert!(
        paused
            .pill
            .pixels()
            .iter()
            .any(|p| [p.red(), p.green(), p.blue()] == [255, 211, 148])
    );
    hud.set_quick_panel(recording_panel(RecordingState::Idle, 779));
    assert!(render().pill.data() == off.pill.data());
}

#[tokio::test]
async fn watcher_changes_only_the_passive_header_and_keeps_every_popover_hit() {
    use deskdive::daemon::WatchState;
    let scene = companion_scene(PillState::Listening);
    let host = scene.bounds;
    let mut fonts = cosmic_text::FontSystem::new();
    let hud = FakeOverlay::new();
    hud.present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    for locale in Locale::ALL {
        let mut model = panel::QuickPanel {
            active_route: Some("Studio / long route ".repeat(5)),
            ..Default::default()
        };
        let anchor = PillLayout::new(&scene, host).bounds;
        let mut render = |model: &panel::QuickPanel| {
            panel::render(model, locale, anchor, host, 1., &mut fonts).unwrap()
        };
        let idle = render(&model);
        for state in [
            WatchState::Watching,
            WatchState::Matched,
            WatchState::LocalOnly,
            WatchState::Unavailable,
        ] {
            model.watch.state = state;
            hud.set_quick_panel(model.clone());
            assert!(!hud.panel_open());
            let view = render(&model);
            assert_eq!(view.bounds, idle.bounds);
            assert!(view.targets().eq(idle.targets()));
            let header = view.bounds.width as usize * 64 * 4;
            let (before, rest) = idle.pixels.data().split_at(header);
            let (after, body) = view.pixels.data().split_at(header);
            assert!(before != after);
            assert!(rest == body);
        }
    }
}

#[tokio::test]
async fn idle_recording_has_no_extra_surface_or_popover_height() {
    use deskdive::config::HudStyle;
    let scene = companion_scene(PillState::Ready);
    let hud = FakeOverlay::with_options(HudOptions {
        style: HudStyle::Companion,
        ..Default::default()
    });
    hud.present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    let before = hud.render().unwrap().unwrap();
    let mut idle = panel::QuickPanel::default();
    idle.recording.last_file = Some("last.mp4".into());
    hud.set_quick_panel(idle.clone());
    let after = hud.render().unwrap().unwrap();
    assert_eq!(before.layout.bounds, after.layout.bounds);
    assert!(before.pill.data() == after.pill.data());
    assert!(before.canvas.data() == after.canvas.data());
    let anchor = PillLayout::new(&scene, scene.bounds).bounds;
    let mut fonts = cosmic_text::FontSystem::new();
    let view = panel::render(&idle, Locale::En, anchor, scene.bounds, 1., &mut fonts).unwrap();
    assert_eq!((view.bounds.width, view.bounds.height), (336, 424));
}

#[tokio::test]
async fn tray_only_temporarily_shows_a_recording_pill_and_restores_on_stop() {
    use deskdive::{config::HudStyle, tray::TrayAvailability};
    let hud = FakeOverlay::with_options(HudOptions {
        style: HudStyle::TrayOnly,
        locale: Locale::Ru,
        ..Default::default()
    });
    hud.set_tray_availability(TrayAvailability::Available);
    hud.present_hud(companion_scene(PillState::Ready), HudContext::default())
        .await
        .unwrap();
    let render = || hud.render().unwrap().unwrap();
    assert_eq!(render().pill.width(), 1);
    let mut panel = recording_panel(RecordingState::Recording, 84);
    panel.settings.hud_style = HudStyle::TrayOnly;
    hud.set_quick_panel(panel.clone());
    let showing = render();
    assert_eq!(showing.pill.height(), 44);
    assert_eq!(ink(&showing.pill, 21, 31), [217, 78, 40, 255]);
    assert!(showing.layout.stop.is_some());
    hud.toggle_quick_panel();
    hud.render().unwrap();
    assert!(
        hud.panel_targets().iter().any(
            |(_, t)| *t == panel::PanelTarget::Action(PanelAction::SetHudStyle(HudStyle::Pill))
        )
    );
    hud.toggle_quick_panel();
    panel.recording = RecordingStatus::default();
    hud.set_quick_panel(panel);
    assert_eq!(render().pill.width(), 1);
}

#[tokio::test]
async fn russian_trusted_cards_keep_one_slot_and_fixed_decisions_during_recording() {
    use deskdive::daemon::{AgentPermissionRequest, JobRef};
    let title = "Ёжик, Йод, Щука, Ъъ, Ыы, ёйщ — сохранить документ";
    let prompt = ReviewPrompt {
        review_id: 8,
        presentation_id: 9,
        details: ReviewDetails::from_summary(title),
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
    };
    for (state, card) in [
        (
            PillState::Reviewing(prompt.clone()),
            TrustedPresentation::DesktopReview {
                prompt,
                preview: None,
            },
        ),
        (
            PillState::Running,
            TrustedPresentation::AgentPermission {
                presentation_id: 10,
                uplink_name: "Агент".into(),
                request: AgentPermissionRequest {
                    job_ref: JobRef(uuid::Uuid::new_v4()),
                    request_id: "9".into(),
                    title: title.into(),
                    allow_once: Some("once".into()),
                    reject_once: None,
                },
            },
        ),
    ] {
        let hud = FakeOverlay::with_options(HudOptions {
            scale: Some(2.),
            locale: Locale::Ru,
            ..Default::default()
        });
        hud.present_trusted(companion_scene(state), HudContext::default(), card.clone())
            .await
            .unwrap();
        let baseline = hud.render().unwrap().unwrap();
        hud.set_quick_panel(recording_panel(RecordingState::Recording, 3661));
        hud.toggle_quick_panel();
        let rec = hud.render().unwrap().unwrap();
        assert!(!hud.panel_open());
        assert_eq!(hud.active_trusted(), Some(card));
        assert_eq!(baseline.layout.bounds, rec.layout.bounds);
        assert_eq!(baseline.layout.stop, rec.layout.stop);
        assert_eq!(baseline.layout.confirm, rec.layout.confirm);
        assert_eq!(baseline.layout.cancel, rec.layout.cancel);
        let red = [217, 78, 40, 255];
        let stop = rec.layout.stop.unwrap();
        let top = stop.y as u32 + stop.height;
        let bottom = rec.layout.cancel.unwrap().y as u32;
        let dot = (top..bottom).any(|y| {
            (24..rec.pill.width() - 24)
                .any(|x| ink(&rec.pill, x, y) == red && ink(&baseline.pill, x, y) != red)
        });
        assert!(dot);
        assert!(baseline.canvas.data() == rec.canvas.data());
    }
}

#[tokio::test]
async fn recording_row_dispatches_one_explicit_action_and_wraps_localized_errors() {
    use futures::{FutureExt, StreamExt};
    use panel::PanelTarget::{Action, Language};
    let hud = FakeOverlay::with_options(HudOptions {
        locale: Locale::Ru,
        ..Default::default()
    });
    let scene = companion_scene(PillState::Ready);
    hud.present_hud(scene.clone(), HudContext::default())
        .await
        .unwrap();
    let mut actions = hud.panel_actions();
    for (state, expected) in [
        (RecordingState::Idle, PanelAction::StartRecording),
        (RecordingState::Failed, PanelAction::StartRecording),
        (RecordingState::Recording, PanelAction::StopRecording),
        (RecordingState::ProtectedPaused, PanelAction::StopRecording),
    ] {
        hud.set_quick_panel(recording_panel(state, 84));
        hud.toggle_quick_panel();
        hud.render().unwrap();
        gesture(&hud, Action(expected.clone()));
        assert_eq!(actions.next().now_or_never(), Some(Some(expected)));
        assert!(!hud.panel_open());
    }
    let mut fonts = cosmic_text::FontSystem::new();
    let mut panel = recording_panel(RecordingState::Idle, 0);
    let anchor = PillLayout::new(&scene, scene.bounds).bounds;
    let mut render = |p: &panel::QuickPanel| {
        panel::render(p, Locale::Ru, anchor, scene.bounds, 1., &mut fonts).unwrap()
    };
    let view = render(&panel);
    let row = view
        .targets()
        .find(|(_, t)| **t == Action(PanelAction::StartRecording))
        .unwrap()
        .0;
    assert_eq!(row.height, 36);
    let language_y = |v: &panel::PanelView| v.targets().find(|(_, t)| **t == Language).unwrap().0.y;
    assert_eq!(language_y(&view), row.y + 36 + 4);
    panel.recording.state = RecordingState::Unavailable;
    let unavailable = render(&panel);
    assert_eq!(unavailable.hit_test(row.x + 5, row.y + 5), None);
    assert!(!unavailable.targets().any(|(_, t)| matches!(
        t,
        Action(PanelAction::StartRecording | PanelAction::StopRecording)
    )));
    panel.recording.error_code = Some(RecordingErrorCode::NoFfmpeg);
    let error = render(&panel);
    assert!(language_y(&error) > language_y(&unavailable));
    assert!(error.bounds.height > unavailable.bounds.height);
    panel.recording.error_detail = Some("private".into());
    assert!(error.pixels.data() == render(&panel).pixels.data());
    panel.recording.error_code = Some(RecordingErrorCode::CleanUnsupported);
    assert!(error.pixels.data() != render(&panel).pixels.data());
}

#[tokio::test]
async fn pill_and_tray_navigate_the_same_picker_and_dispatch_one_exact_trace() {
    use deskdive::i18n::Locale;
    use futures::{FutureExt, StreamExt};
    use panel::PanelTarget::{Action, Language};
    let hud = FakeOverlay::new();
    let mut actions = hud.panel_actions();
    let id = uuid::Uuid::new_v4();
    hud.present_hud(companion_scene(PillState::Listening), HudContext::default())
        .await
        .unwrap();
    hud.set_quick_panel(panel::QuickPanel {
        last_trace: Some((id, 105)),
        ..Default::default()
    });
    hud.click(21, 22);
    hud.render().unwrap();
    gesture(&hud, Language);
    assert!(actions.next().now_or_never().is_none());
    hud.render().unwrap();
    let stale = hud.panel_targets()[1].0;
    hud.set_locale(Locale::Ja);
    hud.click_panel(stale.x + 4, stale.y + 4);
    assert!(actions.next().now_or_never().is_none());
    hud.render().unwrap();
    gesture(&hud, Action(PanelAction::SetLocale(Locale::PtBr)));
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::SetLocale(Locale::PtBr)))
    );
    hud.set_locale(Locale::PtBr);
    hud.render().unwrap();
    gesture(
        &hud,
        Action(PanelAction::ReplayHistory {
            session_id: id,
            timestamp_ms: 105,
        }),
    );
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::ReplayHistory {
            session_id: id,
            timestamp_ms: 105
        }))
    );
    assert!(!hud.panel_open());
    hud.toggle_quick_panel();
    hud.render().unwrap();
    gesture(&hud, Action(PanelAction::ToggleMute));
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::ToggleMute))
    );
    assert!(actions.next().now_or_never().is_none());
}

#[tokio::test]
async fn standalone_pill_keeps_the_sheet_during_an_ordinary_refresh() {
    let hud = FakeOverlay::new();
    let ready = companion_scene(PillState::Ready);
    hud.present(ready.clone()).await.unwrap();
    hud.click(42, 22);
    hud.present(ready).await.unwrap();
    hud.render().unwrap();
    assert!(
        hud.panel_targets()
            .iter()
            .any(|(_, target)| *target == panel::PanelTarget::Action(PanelAction::Pause))
    );
    hud.toggle_quick_panel();
    assert!(hud.panel_targets().is_empty());
}

#[tokio::test]
async fn policy_review_notices_render_distinctly_and_keep_stop_in_each_locale() {
    use deskdive::control::policy::{ReviewReason, ReviewSource};
    let control = Arc::new(Harness::default()).start().await;
    let mut details = control.status().await.unwrap().supervision.unwrap();
    let overlay = FakeOverlay::new();
    let scene = companion_scene(PillState::Running);
    for locale in Locale::ALL {
        overlay.set_locale(locale);
        let mut notices = Vec::new();
        for (source, reason) in [
            (ReviewSource::LocalPolicy, ReviewReason::ActionRestricted),
            (
                ReviewSource::ExternalEvaluator,
                ReviewReason::EvaluatorRequested,
            ),
        ] {
            details.policy_reason = Some(PolicyRestriction::RequireReview { source, reason });
            overlay
                .present_hud(
                    scene.clone(),
                    HudContext {
                        notice: details.messages().next(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let frame = overlay.render().unwrap().unwrap();
            assert!(frame.layout.stop.is_some());
            assert!(frame.layout.bounds.width <= scene.bounds.width);
            notices.push(frame.pill);
        }
        assert!(notices[0].data() != notices[1].data(), "{locale:?}");
    }
}

#[tokio::test]
async fn paused_hud_uses_the_review_reason_in_each_locale_and_clears_on_resume() {
    let overlay = FakeOverlay::new();
    let mut scene = companion_scene(PillState::Paused);
    scene.bounds.width = 1400;
    for &locale in &Locale::ALL {
        overlay.set_locale(locale);
        overlay
            .present_hud(scene.clone(), HudContext::default())
            .await
            .unwrap();
        let plain = overlay.render().unwrap().unwrap();
        let reason = PauseCause::Review(ReviewRejection::TargetChanged);
        overlay
            .present_hud(
                scene.clone(),
                HudContext {
                    pause_cause: Some(reason),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let paused = overlay.render().unwrap().unwrap();
        assert_ne!(plain.pill.data(), paused.pill.data());
        assert!(paused.layout.stop.is_some() && paused.layout.resume.is_some());
        let mut ready = scene.clone();
        ready.pill = PillState::Ready;
        overlay
            .present_hud(
                ready.clone(),
                HudContext {
                    pause_cause: Some(reason),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let resumed = overlay.render().unwrap().unwrap();
        overlay
            .present_hud(ready, HudContext::default())
            .await
            .unwrap();
        assert_eq!(
            resumed.pill.data(),
            overlay.render().unwrap().unwrap().pill.data()
        );
    }
}
