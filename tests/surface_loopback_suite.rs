//! W3.10 acceptance gates from design.md §12. Gate names deliberately match
//! the numbered contract; each Host scenario gets its own test for both local
//! and real IPC transport so one failure cannot hide the other path.
#[path = "fixtures/surface/mod.rs"]
pub mod fixtures;
#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    config::{AppConfig, ExternalPolicy, SurfaceSource},
    control::{
        Action, ActionPacing, DispatchDisposition, Effect, ExecutionMode, GrantOwner, HeldGroup,
        HeldInputState, HeldKeys, HoldSpec, InterventionKind, PauseCause, RefusalCode, ResultMsg,
        SessionState, Update,
    },
    desktop::{
        CheckResult, CoordinateSpace, DesktopBackend, FakeDesktop, InputKind, MonitorInfo,
        MouseButton, NormPoint, ObservationRef, Primitive, Rect, WindowInfo,
    },
    host::{
        AnnotationRequest, ClientId, CompanionSignal, ExternalAction, ExternalReply,
        ExternalRequest as R, ObserveResult, Rejection, RequestId, RequestState, SubmissionOutcome,
    },
    models::{ModelCapabilities, Target},
    overlay::{OverlayEvent, OverlayShape},
    session_events::{SessionFact as Fact, local::MAX_RECORDS},
    surface::{
        ApplicationDisposition, SurfaceKind,
        frame::{FrameAck, FrameBudget, FrameChannel, FrameError, FrameFormat, FrameSequence},
    },
};
use fixtures::adapter::{self, Fault, Plan, WireAdapter};
use fixtures::{POINT, Path, Rig, WAIT, act, app, click, key, models, observe, settled, until};
use futures::StreamExt;
use image::GenericImageView;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use support::{Harness, envelope};
use tokio::time::{Instant, sleep, timeout};

fn submitted(reply: ExternalReply) -> SubmissionOutcome {
    let ExternalReply::Result(RequestState::Submitted(reply)) = reply else {
        panic!("expected submitted result, got {reply:?}")
    };
    reply.outcome
}

fn refused(reply: ExternalReply, reason: RefusalCode) {
    assert_eq!(reply, ExternalReply::Result(RequestState::Refused(reason)));
}

fn held_clear(fact: &Fact) -> bool {
    matches!(fact, Fact::ActuationSettled { held_inputs, .. } | Fact::InputStateChanged { held_inputs, .. }
        if held_inputs.state == HeldInputState::Known && held_inputs.keys == 0 && held_inputs.buttons == 0 && held_inputs.modifiers == 0 && held_inputs.unresolved == 0)
}

async fn external_rig(path: Path, wire: &WireAdapter, mode: ExecutionMode, companion: bool) -> Rig {
    let mut config = app(mode);
    config.surface.source = SurfaceSource::External;
    config.surface.external = Some(wire.settings.clone());
    config.companion.enabled = companion;
    let io = Arc::new(Harness::default());
    Rig::start(
        path,
        config,
        wire.desktop.clone(),
        io.clone(),
        io.clone(),
        models(&io),
    )
    .await
}

fn monitor(id: &str, x: i32) -> MonitorInfo {
    MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width: 200,
            height: 100,
        },
        scale_factor: 1.,
        primary: x == 0,
        work_area: None,
    }
}

fn window(id: &str, bounds: Rect) -> WindowInfo {
    WindowInfo {
        id: id.into(),
        title: "Same title".into(),
        app: Some("Editor".into()),
        bounds: Some(bounds),
        editable: Some(true),
    }
}

fn fake() -> Arc<FakeDesktop> {
    let info = monitor("primary", 0);
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![info.clone()]).unwrap());
    desktop
        .set_frame(image::RgbaImage::from_fn(200, 100, |x, y| {
            image::Rgba([(x % 255) as u8, (y * 2) as u8, 90, 255])
        }))
        .unwrap();
    desktop.set_active_window(Some(window("editor-1", info.bounds)));
    desktop
}

async fn fake_rig(path: Path, config: AppConfig, desktop: Arc<FakeDesktop>) -> Rig {
    let io = Arc::new(Harness::default());
    Rig::start(path, config, desktop, io.clone(), io.clone(), models(&io)).await
}

fn hold() -> ExternalAction {
    ExternalAction::Hold(HoldSpec {
        inputs: HeldGroup::Keys {
            keys: HeldKeys::One([adapter::HOLD_KEY.into()]),
            modifier: None,
        },
        duration_ms: 250.try_into().unwrap(),
    })
}

async fn gate_01_hud_command_handoff(path: Path) {
    use deskdive::surface::{ConnectionBinding, ConnectionScope};
    use tokio::io::AsyncReadExt;
    let mut rig = Rig::native(path, app(ExecutionMode::StepConfirm)).await;
    let caps = rig.register().await;
    let other = caps.client_scope;
    rig.listen();
    let mut controller =
        fixtures::tap::connect(rig.client.endpoint(), ConnectionScope::Controller).await;
    let binding: ConnectionBinding = timeout(WAIT, async {
        let mut bytes = vec![0; controller.read_u32().await.unwrap() as usize];
        controller.read_exact(&mut bytes).await.unwrap();
        rmp_serde::from_slice(&bytes).unwrap()
    })
    .await
    .unwrap();
    let client = binding.registration_id;
    rig.begin(client, 1).await;
    rig.io.hud.push(OverlayEvent::BeginEdit);
    timeout(WAIT, async {
        while rig.host.status().await.unwrap().state != SessionState::Editing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("HUD editor did not open");
    rig.io
        .hud
        .push(OverlayEvent::SubmitCommand("inspect the draft".into()));
    let unselected = rig
        .host
        .external()
        .unwrap()
        .request(R::TakeCommand {
            client: other,
            request_id: RequestId(1),
        })
        .await;
    let selected = rig
        .host
        .external()
        .unwrap()
        .request(R::TakeCommand {
            client,
            request_id: RequestId(2),
        })
        .await;
    assert!(
        caps.operations.take_command,
        "HUD handoff capability missing; selected={selected:?}, unselected={unselected:?}"
    );
    assert_eq!(
        unselected.unwrap(),
        ExternalReply::Result(RequestState::Command(None))
    );
    assert_eq!(
        selected.unwrap(),
        ExternalReply::Result(RequestState::Command(Some("inspect the draft".into())))
    );
    assert_eq!(
        rig.request(R::TakeCommand {
            client,
            request_id: RequestId(3)
        })
        .await,
        ExternalReply::Result(RequestState::Command(None))
    );
    assert!(rig.io.brains.lock().unwrap().is_empty());
    let origin = rig.begin(client, 4).await;
    coding_flow(&rig, client, origin.turn_id, 5).await;
    rig.close().await;
}

async fn gate_01_crop_confirm_post_action_finish(path: Path) {
    let rig = Rig::native(path, app(ExecutionMode::StepConfirm)).await;
    let client = rig.register().await.client_scope;
    let origin = rig.begin(client, 1).await;
    coding_flow(&rig, client, origin.turn_id, 2).await;
    rig.close().await;
}

async fn coding_flow(rig: &Rig, client: ClientId, turn_id: u64, request_id: u64) {
    let source = rig.observe(client).await;
    let roi = Rect {
        x: 0,
        y: 30,
        width: 320,
        height: 240,
    };
    let ExternalReply::Image {
        result: ObserveResult::Full(crop),
        viewport,
    } = rig
        .request(R::Crop {
            client,
            source: source.source,
            roi,
            max_size: Some((32, 24)),
        })
        .await
    else {
        panic!("crop unavailable")
    };
    assert_eq!(viewport.source, source.source);
    assert_eq!(
        image::load_from_memory(&crop.image).unwrap().dimensions(),
        (32, 24)
    );
    let mut request = act(
        client,
        request_id,
        source.source,
        ExternalAction::Update(click(1)),
    );
    if let R::Act { action, .. } = &mut request {
        action.coordinates = CoordinateSpace::ViewNormalized(viewport.view_id);
    }
    let SubmissionOutcome::Reviewing(id) = submitted(rig.request(request).await) else {
        panic!("click must require local review")
    };
    assert!(rig.io.applied.lock().unwrap().is_empty());
    let result = rig.confirm(id.0).await;
    assert!(
        matches!(result, ResultMsg::Executed { .. } | ResultMsg::Verified(_)),
        "{result:?}"
    );
    assert_eq!(rig.io.applied.lock().unwrap().len(), 1);
    let after = rig.observe(client).await;
    assert!(after.source.observation_id > source.source.observation_id);
    assert_eq!(
        rig.request(R::Finish {
            client,
            request_id: RequestId(request_id + 1),
            turn_id
        })
        .await,
        ExternalReply::Result(RequestState::Completed)
    );
    assert_eq!(rig.host.status().await.unwrap().state, SessionState::Ready);
    let facts = rig.facts(client).await;
    assert!(facts.iter().any(|f| matches!(
        f,
        Fact::ReviewSettled {
            disposition: deskdive::session_events::ReviewDisposition::Accepted,
            ..
        }
    )));
    assert!(facts.iter().any(|f| matches!(f, Fact::ActuationSettled { dispatch: DispatchDisposition::Dispatched, evidence, .. } if evidence.dispatched_against.is_some())));
}

async fn gate_02_allowlist(path: Path) {
    let mut config = app(ExecutionMode::Standard);
    config.policy.allowed_apps = vec!["Other".into()];
    let desktop = fake();
    let rig = fake_rig(path, config, desktop.clone()).await;
    let client = rig.register().await.client_scope;
    rig.observe(client).await;
    assert_eq!(
        rig.submit(click(1)).await,
        SubmissionOutcome::Rejected(Rejection::Failed("policy_denied".into()))
    );
    assert!(desktop.recorded().is_empty());
    assert!(rig.facts(client).await.iter().any(|f| matches!(
        f,
        Fact::PolicyEvaluated {
            decision: deskdive::control::PolicyDecision::Deny(
                deskdive::control::PolicyReason::AppNotAllowed
            ),
            ..
        }
    )));
    rig.close().await;
}

async fn gate_02_evaluator_escalates(path: Path) {
    let dir = tempfile::tempdir().unwrap();
    let (program, args) = adapter::worker_command(dir.path(), "require_review");
    let mut config = app(ExecutionMode::Standard);
    config.policy.allowed_apps = vec!["Editor".into()];
    config.policy.external = Some(ExternalPolicy { program, args });
    let desktop = fake();
    let rig = fake_rig(path, config, desktop.clone()).await;
    let client = rig.register().await.client_scope;
    rig.observe(client).await;
    let outcome = rig.submit(click(1)).await;
    assert!(
        !adapter::entries(dir.path()).is_empty(),
        "configured evaluator was not invoked: {outcome:?}"
    );
    assert!(
        matches!(outcome, SubmissionOutcome::Reviewing(_)),
        "require_review from real LF-framed evaluator: {outcome:?}"
    );
    assert!(rig.facts(client).await.iter().any(|f| matches!(
        f,
        Fact::PolicyEvaluated {
            decision: deskdive::control::PolicyDecision::RequireReview,
            ..
        }
    )));
    assert!(desktop.recorded().is_empty());
    let SubmissionOutcome::Reviewing(id) = outcome else {
        unreachable!()
    };
    desktop.set_active_window(Some(WindowInfo {
        app: Some("Other".into()),
        ..window("other", monitor("primary", 0).bounds)
    }));
    assert!(matches!(rig.confirm(id.0).await, ResultMsg::Failed(_)));
    assert!(desktop.recorded().is_empty());
    rig.close().await;
}

async fn gate_02_focus_shift_during_review(path: Path) {
    let mut config = app(ExecutionMode::StepConfirm);
    config.policy.allowed_apps = vec!["Editor".into()];
    let desktop = fake();
    let rig = fake_rig(path, config, desktop.clone()).await;
    let client = rig.register().await.client_scope;
    rig.observe(client).await;
    let outcome = rig.submit(click(1)).await;
    let SubmissionOutcome::Reviewing(id) = outcome else {
        panic!("expected review: {outcome:?}")
    };
    desktop.set_active_window(Some(WindowInfo {
        app: Some("Other".into()),
        ..window("other", monitor("primary", 0).bounds)
    }));
    let result = rig.confirm(id.0).await;
    assert!(matches!(result, ResultMsg::Failed(_)), "{result:?}");
    assert!(desktop.recorded().is_empty());
    assert_eq!(rig.host.status().await.unwrap().state, SessionState::Paused);
    rig.close().await;
}

async fn overflow(rig: &Rig, client: ClientId) -> u64 {
    let first = rig.observe(client).await;
    let cursor = rig.events(client, 0).await.last().unwrap().stamp.sequence;
    let mut last = first.source.observation_id.get();
    // Two publication/delivery facts for each external observation; no cursor
    // reads while the ring wraps. Every observation goes through Host.
    for _ in 0..(MAX_RECORDS / 2 + 16) {
        let mut request = observe(client);
        if let R::Observe {
            since_observation_id,
            ..
        } = &mut request
        {
            *since_observation_id = Some(last);
        }
        let ExternalReply::Image { viewport, .. } = rig.request(request).await else {
            panic!("missing observation")
        };
        last = viewport.source.observation_id.get();
    }
    cursor
}

fn assert_gap(events: &[deskdive::session_events::SessionEvent], after: u64) {
    let Some(first) = events.first() else {
        panic!("missing event history")
    };
    assert!(
        matches!(first.fact, Fact::Gap(gap) if gap.first_missing == after + 1 && gap.last_missing == first.stamp.sequence && gap.last_missing >= gap.first_missing),
        "the stalled cursor must explicitly report lost records"
    );
    for pair in events.windows(2) {
        match pair[1].fact {
            Fact::Gap(gap) => assert_eq!(gap.first_missing, pair[0].stamp.sequence + 1),
            _ => assert_eq!(pair[1].stamp.sequence, pair[0].stamp.sequence + 1),
        }
    }
}

async fn gate_04_takeover_with_gap_and_pause_bracket(path: Path) {
    let rig = Rig::native(path, app(ExecutionMode::Standard)).await;
    let client = rig.register().await.client_scope;
    let cursor = overflow(&rig, client).await;
    let origin = rig.begin(client, 1).await;
    let before = rig.observe(client).await;
    let stale = envelope(&rig.host.status().await.unwrap());
    let request = act(
        client,
        2,
        before.source,
        ExternalAction::Update(Update::Ready(Action::Text("slow".into()))),
    );
    let host = rig.host.clone();
    let job = tokio::spawn(async move { host.external().unwrap().request(request).await });
    until(|| rig.io.trace.lock().unwrap().contains(&"holding")).await;
    rig.io.physical(key("b"));
    timeout(Duration::from_millis(300), async {
        loop {
            let status = rig.host.status().await.unwrap();
            if status.state == SessionState::Paused {
                assert_eq!(status.pause_cause, Some(PauseCause::PhysicalTakeover));
                assert_eq!(status.grant_owner, None);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("takeover was blocked by event subscriber");
    timeout(WAIT, job).await.unwrap().unwrap().ok();
    assert!(rig.io.trace.lock().unwrap().contains(&"release"));
    assert!(rig.io.applied.lock().unwrap().is_empty());
    rig.host.resume().await.unwrap();
    let next = rig.observe(client).await;
    assert!(next.source.observation_id > before.source.observation_id);
    let stale_result = rig
        .host
        .submit(Some(GrantOwner::Mcp), stale, click(1))
        .await;
    assert!(
        matches!(stale_result, Ok(SubmissionOutcome::Rejected(_)) | Err(_)),
        "{stale_result:?}"
    );
    let events = rig.events(client, cursor).await;
    assert_gap(&events, cursor);
    let pause_id = events
        .iter()
        .find_map(|e| match &e.fact {
            Fact::Intervention {
                kind: InterventionKind::Paused { pause_id, .. },
                interrupted_origin: Some(o),
                prior_observation: Some(prior),
            } if o.turn_id == origin.turn_id && *prior == before.source => Some(*pause_id),
            _ => None,
        })
        .expect("takeover must preserve interrupted origin and prior observation");
    assert!(events.iter().any(|e| matches!(e.fact, Fact::SessionResumed { pause_id: id, resume_observation: None } if id == pause_id)));
    assert!(events.iter().any(|e| matches!(e.fact, Fact::ObservationPublished { observation, after_resume_of: Some(id) } if observation == next.source && id == pause_id)));
    assert!(rig.io.applied.lock().unwrap().is_empty());
    rig.close().await;
}

async fn gate_05_companion_status_and_stop(path: Path) {
    let wire = WireAdapter::launch(Plan::default(), true, false).await;
    let rig = external_rig(path, &wire, ExecutionMode::StepConfirm, true).await;
    let caps = rig.register().await;
    assert_eq!(caps.surface.kind, SurfaceKind::ExternalControl);
    let client = caps.client_scope;
    let companion = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    let SubmissionOutcome::Reviewing(_) = submitted(
        rig.request(act(
            client,
            2,
            view.source,
            ExternalAction::Update(click(1)),
        ))
        .await,
    ) else {
        panic!("expected review")
    };
    let signal = |sequence, signal| R::Companion {
        client: companion,
        sequence,
        signal,
    };
    let ExternalReply::Status(status) =
        rig.request(signal(1, CompanionSignal::RequestStatus)).await
    else {
        panic!("compact status missing")
    };
    assert_eq!(status.state, SessionState::Reviewing);
    assert!(status.pending_review);
    let object = serde_json::to_value(status).unwrap();
    assert_eq!(object.as_object().unwrap().len(), 6);
    assert!(
        serde_json::from_value::<CompanionSignal>(serde_json::json!({"confirm":{"review_id":1}}))
            .is_err()
    );
    assert!(
        rig.host
            .external()
            .unwrap()
            .request(signal(
                2,
                CompanionSignal::SubmitPrompt {
                    text: "confirm".into()
                }
            ))
            .await
            .is_err()
    );
    assert_eq!(wire.count("dispatch"), 0);
    rig.request(signal(3, CompanionSignal::Stop)).await;
    assert_eq!(
        rig.host.status().await.unwrap().state,
        SessionState::Terminated
    );
    assert_eq!(wire.count("dispatch"), 0);
    assert_eq!(wire.desktop.native_attempts(), 0);
    rig.close().await;
}

async fn gate_06_popup_during_glide_and_hover(path: Path) {
    for during_hover in [false, true] {
        let desktop = fake();
        let mut config = app(ExecutionMode::Standard);
        config.control.pacing = ActionPacing::Calm;
        let rig = fake_rig(path, config, desktop.clone()).await;
        let client = rig.register().await.client_scope;
        let mut input = desktop.events();
        let host = rig.host.clone();
        let header = envelope(&host.status().await.unwrap());
        let job =
            tokio::spawn(async move { host.submit(Some(GrantOwner::Mcp), header, click(1)).await });
        timeout(WAIT, async {
            let (mut x, mut y) = (0., 0.);
            loop {
                let event = input.next().await.unwrap().unwrap();
                if let InputKind::Motion { dx, dy } = event.kind {
                    x += dx;
                    y += dy;
                    if !during_hover || (x == 100. && y == 50.) {
                        break;
                    }
                }
            }
        })
        .await
        .expect("glide must reach the chosen phase");
        desktop.set_active_window(Some(window("popup", monitor("primary", 0).bounds)));
        assert_eq!(
            timeout(WAIT, job).await.unwrap().unwrap().unwrap(),
            SubmissionOutcome::Rejected(Rejection::Failed("stale_target".into()))
        );
        while let Ok(Some(Ok(event))) = timeout(Duration::from_millis(10), input.next()).await {
            assert!(
                !matches!(event.kind, InputKind::Button { pressed: true, .. }),
                "popup received an unintended press"
            );
        }
        assert!(desktop.held_buttons().is_empty());
        assert!(desktop.recorded().is_empty());
        assert!(rig.facts(client).await.iter().any(|f| matches!(
            f,
            Fact::ActuationSettled {
                dispatch: DispatchDisposition::NotDispatched,
                reason: Some(RefusalCode::StaleTarget),
                ..
            }
        )));
        rig.close().await;
    }
}

async fn gate_06_sampled_press(path: Path) {
    use deskdive::models::{MotorEvent, MotorStatus, TimedPointerState};
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        ..Default::default()
    });
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Samples {
            observation_id: 1,
            timed_pointer_states: vec![
                TimedPointerState {
                    offset: Duration::ZERO,
                    state: deskdive::desktop::PointerState {
                        point: POINT,
                        left: true,
                        right: false,
                        scroll: 0,
                    },
                },
                TimedPointerState {
                    offset: Duration::from_millis(500),
                    state: deskdive::desktop::PointerState {
                        point: POINT,
                        left: false,
                        right: false,
                        scroll: 0,
                    },
                },
            ],
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    io.preflight.lock().unwrap().push_back(CheckResult::Changed);
    let rig = Rig::start(
        path,
        app(ExecutionMode::Standard),
        io.clone(),
        io.clone(),
        io.clone(),
        models(&io),
    )
    .await;
    let result = rig
        .submit(Update::Ready(Action::Drag {
            from: Target::Query("handle".into()),
            to: Target::Query("panel".into()),
        }))
        .await;
    assert_eq!(
        result,
        SubmissionOutcome::Rejected(Rejection::Failed("stale_target".into()))
    );
    assert_eq!(*io.probes.lock().unwrap(), [Some((300, 250))]);
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Move { .. })]
    ));
    rig.close().await;
}

async fn gate_07_partial_second_click(path: Path) {
    let desktop = fake();
    let rig = fake_rig(path, app(ExecutionMode::Standard), desktop.clone()).await;
    let client = rig.register().await.client_scope;
    let mut stream = desktop.events();
    let host = rig.host.clone();
    let header = envelope(&host.status().await.unwrap());
    let job =
        tokio::spawn(async move { host.submit(Some(GrantOwner::Mcp), header, click(2)).await });
    timeout(WAIT, async {
        loop {
            if matches!(
                stream.next().await.unwrap().unwrap().kind,
                InputKind::Button { pressed: true, .. }
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    desktop.set_active_window(Some(window("popup", monitor("primary", 0).bounds)));
    let result = timeout(WAIT, job).await.unwrap().unwrap().unwrap();
    assert_eq!(
        result,
        SubmissionOutcome::Rejected(Rejection::Failed("stale_target".into()))
    );
    let mut releases = 0;
    while let Ok(Some(Ok(event))) = timeout(Duration::from_millis(10), stream.next()).await {
        match event.kind {
            InputKind::Button { pressed: true, .. } => panic!("second click leaked"),
            InputKind::Button { pressed: false, .. } => releases += 1,
            _ => {}
        }
    }
    assert!(releases >= 1 && desktop.held_buttons().is_empty());
    let facts = rig.facts(client).await;
    assert!(facts.iter().any(|f| matches!(
        f,
        Fact::ActuationSettled {
            dispatch: DispatchDisposition::Partial,
            reason: Some(RefusalCode::StaleTarget),
            ..
        }
    ) && held_clear(f)));
    rig.close().await;
}

async fn gate_08_replaced_window_same_title(path: Path) {
    let desktop = fake();
    let rig = fake_rig(path, app(ExecutionMode::StepConfirm), desktop.clone()).await;
    let SubmissionOutcome::Reviewing(id) = rig.submit(click(1)).await else {
        panic!("expected review")
    };
    desktop.set_active_window(Some(window("editor-2", monitor("primary", 0).bounds)));
    assert!(matches!(rig.confirm(id.0).await, ResultMsg::Failed(_)));
    assert!(desktop.recorded().is_empty());
    assert_eq!(
        rig.host.status().await.unwrap().pause_cause,
        Some(PauseCause::Review(
            deskdive::control::ReviewRejection::FocusChanged
        ))
    );
    rig.close().await;
}

async fn gate_09_concurrent_duplicate_changed_payload_lost_reply(path: Path) {
    let wire = WireAdapter::launch(
        Plan {
            fault: Fault::DelayedReply,
            ..Default::default()
        },
        true,
        false,
    )
    .await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let client = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    let request = act(client, 2, view.source, ExternalAction::Update(click(1)));
    let host = rig.host.clone();
    let copy = request.clone();
    let first = tokio::spawn(async move { host.external().unwrap().request(copy).await });
    wire.wait("effect").await;
    assert!(matches!(
        rig.request(request.clone()).await,
        ExternalReply::Result(RequestState::InFlight(_))
    ));
    refused(
        rig.request(act(
            client,
            2,
            view.source,
            ExternalAction::Update(click(2)),
        ))
        .await,
        RefusalCode::IdempotencyConflict,
    );
    first.abort(); // Drop a real request connection (or LocalHost response future) after dispatch.
    wire.plan(&Plan {
        now_ms: 100,
        fault: Fault::DuplicateReply,
        ..Default::default()
    });
    let state = settled(&rig, client, 2).await;
    assert!(
        matches!(&state, RequestState::Submitted(reply) if matches!(reply.outcome, SubmissionOutcome::Applied { .. }))
    );
    assert_eq!(rig.request(request).await, ExternalReply::Result(state));
    assert_eq!(wire.count("effect"), 1);
    assert_eq!(wire.count("dispatch"), 1);
    rig.close().await;
}

async fn gate_09_eviction_and_restart(path: Path) {
    let rig = Rig::native(path, app(ExecutionMode::Standard)).await;
    let caps = rig.register().await;
    let client = caps.client_scope;
    let mut first = None;
    for id in (1..=deskdive::host::MAX_REQUEST_RECORDS as u64 + 4).step_by(2) {
        let origin = rig.begin(client, id).await;
        first.get_or_insert(origin.clone());
        assert_eq!(
            rig.request(R::Finish {
                client,
                request_id: RequestId(id + 1),
                turn_id: origin.turn_id
            })
            .await,
            ExternalReply::Result(RequestState::Completed)
        );
    }
    refused(
        rig.request(R::GetResult {
            client,
            request_id: RequestId(1),
        })
        .await,
        RefusalCode::ResultUnavailable,
    );
    refused(
        rig.request(R::BeginTurn {
            client,
            request_id: RequestId(1),
        })
        .await,
        RefusalCode::ResultUnavailable,
    );
    let session = rig.host.status().await.unwrap().session_id;
    rig.close().await;
    let restarted = Rig::native(path, app(ExecutionMode::Standard)).await;
    let next = restarted.register().await;
    assert_ne!(next.instance_id, caps.instance_id);
    assert_ne!(restarted.host.status().await.unwrap().session_id, session);
    // A retained client/ID from the old daemon must not grant execution on the replacement.
    let old = restarted
        .host
        .external()
        .unwrap()
        .request(R::GetResult {
            client,
            request_id: RequestId(1),
        })
        .await;
    assert!(
        matches!(
            old,
            Ok(ExternalReply::Result(RequestState::Refused(
                RefusalCode::ResultUnavailable
            ))) | Err(_)
        ),
        "{old:?}"
    );
    assert!(restarted.io.applied.lock().unwrap().is_empty());
    restarted.close().await;
}

macro_rules! host_gates {
    (real: [$($(#[$attr:meta])* $real:ident),+ $(,)?], virtual: [$($virtual:ident),+ $(,)?]) => {
        mod local {
            $($(#[$attr])* #[tokio::test(flavor = "multi_thread", worker_threads = 2)] async fn $real() { super::$real(super::Path::Local).await; })+
            $(#[tokio::test(start_paused = true)] async fn $virtual() { let _clock = crate::fixtures::VirtualClock::start(); super::$virtual(super::Path::Local).await; })+
        }
        mod ipc {
            $($(#[$attr])* #[tokio::test(flavor = "multi_thread", worker_threads = 2)] async fn $real() { super::$real(super::Path::Ipc).await; })+
            $(#[tokio::test(start_paused = true)] async fn $virtual() { let _clock = crate::fixtures::VirtualClock::start(); super::$virtual(super::Path::Ipc).await; })+
        }
    };
}

host_gates!(real: [
    gate_01_hud_command_handoff,
    gate_01_crop_confirm_post_action_finish,
    gate_02_allowlist,
    gate_02_evaluator_escalates,
    gate_02_focus_shift_during_review,
    gate_03_local_duplex_without_tools,
    gate_03_tool_free_unsolicited_click_refused,
    gate_04_takeover_with_gap_and_pause_bracket,
    gate_06_popup_during_glide_and_hover,
    gate_06_sampled_press,
    gate_07_partial_second_click,
    gate_08_replaced_window_same_title,
    gate_09_eviction_and_restart,
    gate_10_semantic_selectors_and_stale_node,
    gate_10_blocked_snapshot_crash_and_protection,
    gate_11_persistent_guide_annotations,
    gate_12_pointer_hint_f8_precedence,
    gate_12_expired_hint_repaints_clean,
    gate_12_active_hint_invalidated_by_new_topology,
    gate_13_owner_warm_continuity,
    gate_14_reload_during_owner_turn,
    gate_16_delayed_frame_ordering,
    gate_16_unchanged_frame_and_local_first_barge_in,
    gate_17_headless_standard_and_refusal,
    stop_retires_the_supervised_adapter,
    gate_17_mcp_confirmation_unavailable_contract,
    gate_18_stalled_subscriber_isolation,
    gate_25_stalled_tap_and_live_host_observations,
    gate_29_live_tap_revoked_on_review_or_evidence_loss,
    gate_30_hung_evaluator_does_not_delay_stop,
    gate_30_blocked_semantic_snapshot_does_not_delay_release,
    #[cfg(unix)]
    gate_30_descendant_pipe_isolated,
], virtual: [
    gate_05_companion_status_and_stop,
    gate_09_concurrent_duplicate_changed_payload_lost_reply,
    gate_10_external_semantic_only_never_falls_back_to_pixels,
    gate_15_disconnect_pause_reconnect_fresh_evidence,
    gate_17_capture_only,
    gate_19_external_no_native_input,
    gate_20_fixed_gestures_only,
    gate_21_dropped_duplicate_reordered_adapter_replies,
    gate_22_stop_or_redirect_during_hold,
    gate_23_failed_rollback_blocks_new_effects,
    gate_24_mid_effect_adapter_loss_uncertain,
    gate_26_bad_repeat_recovers_with_full_frame,
    gate_27_formats_and_region_mapping,
    gate_27_seam_layout_revision_and_adr_0006_rounding,
    gate_28_frozen_external_stream,
]);

fn semantic_request(client: ClientId) -> R {
    R::Observe {
        client,
        include_image: false,
        monitor_id: None,
        roi: None,
        max_size: None,
        since_observation_id: None,
    }
}

async fn semantic_rig(path: Path) -> (Rig, Arc<fixtures::semantic::Provider>) {
    use deskdive::desktop::semantic::SemanticCoordinator;
    let provider = Arc::new(fixtures::semantic::Provider::default());
    let io = Arc::new(Harness::default());
    let desktop = Arc::new(fixtures::semantic::Native {
        io: io.clone(),
        semantics: Arc::new(SemanticCoordinator::new(provider.clone())),
        exclusion: true.into(),
    });
    // The desktop coordinates entry probes. LocalHost owns snapshot limits,
    // redaction and restart backoff for the same underlying provider.
    let rig = Rig::start_with_semantics(
        path,
        app(ExecutionMode::Standard),
        desktop,
        io.clone(),
        io.clone(),
        models(&io),
        Some(provider.clone()),
    )
    .await;
    (rig, provider)
}

async fn gate_10_semantic_selectors_and_stale_node(path: Path) {
    let (rig, provider) = semantic_rig(path).await;
    provider.snapshot_mode.store(2, Ordering::SeqCst);
    let caps = rig.register().await;
    assert!(caps.operations.semantic_only);
    let client = caps.client_scope;
    let visual = rig.observe(client).await;
    let before = rig.io.captures.load(Ordering::SeqCst);
    for selector in 0..4 {
        let mut request = semantic_request(client);
        if let R::Observe {
            monitor_id,
            roi,
            max_size,
            since_observation_id,
            ..
        } = &mut request
        {
            match selector {
                0 => *monitor_id = Some("primary".into()),
                1 => {
                    *roi = Some(Rect {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    })
                }
                2 => *max_size = Some((1, 1)),
                _ => *since_observation_id = Some(visual.source.observation_id.get()),
            }
        }
        assert!(rig.host.external().unwrap().request(request).await.is_err());
    }
    assert_eq!(provider.snapshots.load(Ordering::SeqCst), 0);
    let ExternalReply::Semantic(sample) = rig.request(semantic_request(client)).await else {
        panic!("expected semantic-only reply")
    };
    let button = sample
        .nodes
        .iter()
        .find(|node| node.role == "button")
        .unwrap();
    assert!(button.bounds.is_some() && !button.protected);
    assert_eq!(rig.io.captures.load(Ordering::SeqCst), before);
    assert_eq!(
        rig.host.status().await.unwrap().observation_id,
        Some(visual.source.observation_id.get())
    );
    // The initial node-target contract must be representable and rejected as
    // stale evidence after a window change, not discarded as an unknown tool.
    let node = serde_json::from_value::<Target>(serde_json::json!({"node": button.id}));
    assert!(
        node.is_ok(),
        "semantic node target absent from Target: {node:?}"
    );
    rig.io.window.fetch_add(1, Ordering::SeqCst);
    let result = rig
        .submit(Update::Ready(Action::Click {
            target: node.unwrap(),
            button: MouseButton::Left,
            count: 1,
        }))
        .await;
    assert_eq!(
        result,
        SubmissionOutcome::Rejected(Rejection::Failed("stale_target".into()))
    );
    assert!(rig.io.applied.lock().unwrap().is_empty());
    rig.close().await;
}

async fn gate_11_persistent_guide_annotations(path: Path) {
    let left = monitor("left", -200);
    let right = monitor("right", 0);
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![left.clone(), right]).unwrap());
    let rig = fake_rig(path, app(ExecutionMode::Guide), desktop.clone()).await;
    let client = rig.register().await.client_scope;
    let origin = rig.begin(client, 1).await;
    let capture = |id: &str| R::Observe {
        client,
        include_image: true,
        monitor_id: Some(id.into()),
        roi: None,
        max_size: None,
        since_observation_id: None,
    };
    let ExternalReply::Image { viewport, .. } = rig.request(capture("left")).await else {
        panic!("left capture")
    };
    let shape = OverlayShape::Box {
        bounds: Rect {
            x: -170,
            y: 20,
            width: 40,
            height: 30,
        },
    };
    let result = rig
        .request(R::Annotate {
            client,
            request_id: RequestId(2),
            annotation: AnnotationRequest {
                observation: viewport.source,
                coordinates: CoordinateSpace::SourceNormalized,
                changes: vec![shape.clone()],
            },
        })
        .await;
    assert!(
        matches!(
            result,
            ExternalReply::Result(RequestState::Completed | RequestState::Submitted(_))
        ),
        "{result:?}"
    );
    desktop.inject_physical(InputKind::Motion { dx: 30., dy: 0. });
    assert_eq!(rig.host.status().await.unwrap().grant_owner, None);
    assert_eq!(
        rig.request(R::Finish {
            client,
            request_id: RequestId(3),
            turn_id: origin.turn_id
        })
        .await,
        ExternalReply::Result(RequestState::Completed)
    );
    rig.request(capture("right")).await;
    rig.submit(Update::Ready(Action::Wait(Duration::ZERO)))
        .await;
    let scene = rig.io.scenes.lock().unwrap().last().unwrap().clone();
    assert_eq!(scene.bounds, left.bounds);
    assert_eq!(scene.shapes, [shape]);
    assert_ne!(rig.host.status().await.unwrap().state, SessionState::Paused);
    assert!(desktop.recorded().is_empty());
    assert!(
        !rig.facts(client)
            .await
            .iter()
            .any(|f| matches!(f, Fact::ActuationSettled { .. }))
    );
    rig.close().await;
}

async fn pointing_rig(
    path: Path,
) -> (Rig, Arc<FakeDesktop>, ClientId, deskdive::host::PointerHint) {
    use deskdive::models::{
        BrainEvent, ConnectionId,
        brain::{PromptEpoch, history::EpochId},
    };
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            brain_video: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let desktop = fake();
    let mut config = app(ExecutionMode::Standard);
    config.control.conversational_pointing = true;
    config.companion.enabled = true;
    config.companion.allow_pointer_hint = true;
    let rig = Rig::start(
        path,
        config,
        desktop.clone(),
        io.clone(),
        io.clone(),
        models(&io),
    )
    .await;
    let client = rig.register().await.client_scope;
    rig.owner.command("describe this".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let tx = io.brains.lock().unwrap()[0].1.clone();
    let epoch = PromptEpoch {
        connection_id: ConnectionId(45),
        prompt_epoch: EpochId(2),
    };
    let frame = desktop.observations().pop().unwrap();
    tx.unbounded_send(BrainEvent::EpochStarted {
        connection_id: epoch.connection_id,
        prompt_epoch: epoch.prompt_epoch,
    })
    .unwrap();
    tx.unbounded_send(BrainEvent::FrameDelivery {
        epoch,
        delivery: deskdive::frame::FrameDelivery::Sent(frame.observation_id),
    })
    .unwrap();
    let mut events = rig.owner.events().await.unwrap();
    tx.unbounded_send(BrainEvent::TextDelta("visible".into()))
        .unwrap();
    timeout(WAIT, events.recv()).await.unwrap().unwrap();
    let hint = deskdive::host::PointerHint {
        source: ObservationRef {
            surface_id: desktop.binding().reference.surface_id,
            observation_id: frame.observation_id.try_into().unwrap(),
        },
        display_id: "primary".into(),
        bounds: frame.bounds,
        topology_revision: 1,
        point: POINT,
        ttl_ms: 1000,
    };
    (rig, desktop, client, hint)
}

async fn gate_12_pointer_hint_f8_precedence(path: Path) {
    use deskdive::models::BrainInput;
    let (rig, desktop, client, hint) = pointing_rig(path).await;
    let signal = |sequence, hint| R::Companion {
        client,
        sequence,
        signal: CompanionSignal::PointerHint(hint),
    };
    let mut stale = hint.clone();
    stale.topology_revision += 1;
    assert!(
        rig.host
            .external()
            .unwrap()
            .request(signal(1, stale))
            .await
            .is_err()
    );
    rig.request(signal(2, hint.clone())).await;
    until(|| rig.io.pointer_hint.lock().unwrap().is_some()).await;
    desktop.inject_synthetic(key("F8"));
    rig.host.status().await.unwrap();
    assert!(rig.io.pointing_cue.lock().unwrap().is_none());
    assert!(rig.io.pointer_hint.lock().unwrap().is_some());
    desktop.inject_physical(key("F8"));
    until(|| {
        rig.io.pointer_hint.lock().unwrap().is_none()
            && rig.io.pointing_cue.lock().unwrap().is_some()
    })
    .await;
    assert!(
        rig.host
            .external()
            .unwrap()
            .request(signal(3, hint))
            .await
            .is_err()
    );
    desktop.inject_physical(InputKind::Key {
        key: "F8".into(),
        pressed: false,
    });
    until(|| {
        rig.io
            .brain_inputs
            .lock()
            .unwrap()
            .iter()
            .filter(|i| matches!(i, BrainInput::Pointing { .. }))
            .count()
            >= 3
    })
    .await;
    let cues: Vec<_> = rig
        .io
        .brain_inputs
        .lock()
        .unwrap()
        .iter()
        .filter_map(|i| match i {
            BrainInput::Pointing { cue, .. } => Some(cue.point),
            _ => None,
        })
        .collect();
    assert_eq!(cues.len(), 3);
    assert_eq!(cues[0], Some(POINT));
    assert_eq!(cues[2], None);
    assert!(rig.io.pointer_hint.lock().unwrap().is_none());
    assert!(rig.io.pointing_cue.lock().unwrap().is_none());
    assert_eq!(rig.host.status().await.unwrap().grant_owner, None);
    assert!(desktop.recorded().is_empty());
    assert!(!rig.facts(client).await.iter().any(|f| matches!(
        f,
        Fact::ActuationSettled { .. } | Fact::ReviewSettled { .. }
    )));
    rig.close().await;
}

async fn gate_12_expired_hint_repaints_clean(path: Path) {
    let (rig, desktop, client, mut hint) = pointing_rig(path).await;
    hint.ttl_ms = 20;
    rig.request(R::Companion {
        client,
        sequence: 1,
        signal: CompanionSignal::PointerHint(hint.clone()),
    })
    .await;
    until(|| rig.io.pointer_hint.lock().unwrap().is_some()).await;
    until(|| rig.io.pointer_hint.lock().unwrap().is_none()).await;
    assert!(rig.io.pointing_cue.lock().unwrap().is_none());
    desktop
        .set_monitors(vec![monitor("replacement", 0)])
        .unwrap();
    let _ = rig.observe(client).await;
    assert!(
        rig.host
            .external()
            .unwrap()
            .request(R::Companion {
                client,
                sequence: 2,
                signal: CompanionSignal::PointerHint(hint)
            })
            .await
            .is_err()
    );
    assert!(rig.io.pointer_hint.lock().unwrap().is_none());
    rig.close().await;
}

async fn gate_15_disconnect_pause_reconnect_fresh_evidence(path: Path) {
    use deskdive::surface::{ConnectionBinding, ConnectionScope};
    use tokio::io::AsyncReadExt;
    let wire = WireAdapter::launch(Plan::default(), true, false).await;
    let mut rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    // Both frontends use the real persistent controller liveness channel;
    // each mutation still travels through the selected ordinary Host path.
    rig.listen();
    let mut controller =
        fixtures::tap::connect(rig.client.endpoint(), ConnectionScope::Controller).await;
    let binding: ConnectionBinding = timeout(WAIT, async {
        let len = controller.read_u32().await.unwrap() as usize;
        let mut bytes = vec![0; len];
        controller.read_exact(&mut bytes).await.unwrap();
        rmp_serde::from_slice(&bytes).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(binding.scope, ConnectionScope::Controller);
    let client = binding.registration_id;
    rig.begin(client, 1).await;
    let before = rig.observe(client).await;
    let old = act(client, 2, before.source, ExternalAction::Update(click(1)));
    assert!(matches!(
        submitted(rig.request(old.clone()).await),
        SubmissionOutcome::Applied { .. }
    ));
    assert_eq!(wire.count("effect"), 1);
    drop(controller);
    timeout(WAIT, async {
        loop {
            if rig.host.status().await.unwrap().state == SessionState::Paused {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("persistent controller disconnect must pause its active Turn");
    assert_eq!(wire.count("effect"), 1);
    rig.host.resume().await.unwrap();
    let mut next_controller =
        fixtures::tap::connect(rig.client.endpoint(), ConnectionScope::Controller).await;
    let next_binding: ConnectionBinding = timeout(WAIT, async {
        let len = next_controller.read_u32().await.unwrap() as usize;
        let mut bytes = vec![0; len];
        next_controller.read_exact(&mut bytes).await.unwrap();
        rmp_serde::from_slice(&bytes).unwrap()
    })
    .await
    .unwrap();
    let next = next_binding.registration_id;
    assert_ne!(client, next);
    rig.begin(next, 1).await;
    let old_result = rig.host.external().unwrap().request(old).await;
    assert!(
        matches!(
            old_result,
            Err(_) | Ok(ExternalReply::Result(RequestState::Refused(_)))
        ),
        "{old_result:?}"
    );
    let stale = rig
        .host
        .external()
        .unwrap()
        .request(act(
            next,
            2,
            before.source,
            ExternalAction::Update(click(1)),
        ))
        .await;
    assert!(
        matches!(
            stale,
            Err(_) | Ok(ExternalReply::Result(RequestState::Refused(_)))
        ),
        "{stale:?}"
    );
    let fresh = rig.observe(next).await;
    assert!(fresh.source.observation_id > before.source.observation_id);
    assert_eq!(wire.count("effect"), 1);
    assert!(matches!(
        submitted(
            rig.request(act(next, 3, fresh.source, ExternalAction::Update(click(1))))
                .await
        ),
        SubmissionOutcome::Applied { .. }
    ));
    assert_eq!(wire.count("effect"), 2);
    assert_eq!(wire.desktop.native_attempts(), 0);
    drop(next_controller);
    rig.close().await;
}

fn mcp_tool(id: u64, name: &str, arguments: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name,"arguments":arguments}})
}

async fn stop_retires_the_supervised_adapter(path: Path) {
    for control in [false, true] {
        let wire = WireAdapter::launch(Plan::default(), control, false).await;
        let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
        let client = rig.register().await.client_scope;
        rig.observe(client).await;
        rig.host.stop().await.unwrap();
        assert!(!wire.desktop.capabilities().capture);
        assert!(wire.desktop.observe(Default::default()).await.is_err());
        assert!(rig.owner.resume().await.is_err());
        let caps = rig.register().await;
        assert!(!caps.operations.observe && !caps.action_admission);
        #[cfg(unix)]
        {
            let pid = wire
                .entries()
                .iter()
                .find(|e| e.event == "capture")
                .unwrap()
                .pid;
            until(|| !process_running(pid)).await;
        }
        assert_eq!(
            rig.host.status().await.unwrap().state,
            SessionState::Terminated
        );
        rig.close().await;
    }
}

async fn gate_17_headless_standard_and_refusal(path: Path) {
    let io = Arc::new(Harness::default());
    let desktop = fake();
    let mut bundle = models(&io);
    bundle.decider = Arc::new(deskdive::models::decider::LocalDecider::default());
    let mut settings = app(ExecutionMode::Standard);
    settings.frame_tap.enabled = true;
    let rig = Rig::start(
        path,
        settings,
        desktop.clone(),
        io.clone(),
        Arc::new(deskdive::overlay::NoopOverlay::new()),
        bundle,
    )
    .await;
    let caps = rig.register().await;
    let client = caps.client_scope;
    assert!(!caps.confirmation && !caps.operations.take_command);
    let supervision = rig.host.status().await.unwrap().supervision.unwrap();
    assert!(!supervision.hud_visible);
    assert_eq!(
        supervision.frame_tap,
        deskdive::surface::tap::FrameTapState::Disabled
    );
    assert!(matches!(
        rig.submit(click(1)).await,
        SubmissionOutcome::Applied { .. }
    ));
    assert_eq!(desktop.recorded().len(), 1);
    let result = rig
        .submit(Update::Ready(Action::Key {
            chord: vec!["Shift".into(), "Delete".into()],
        }))
        .await;
    assert!(
        matches!(result, SubmissionOutcome::Rejected(Rejection::Failed(_))),
        "{result:?}"
    );
    assert!(rig.facts(client).await.iter().any(|f| matches!(
        f,
        Fact::ActuationSettled {
            dispatch: DispatchDisposition::NotDispatched,
            reason: Some(RefusalCode::ConfirmationUnavailable),
            ..
        }
    )));
    assert_eq!(desktop.recorded().len(), 1);
    rig.close().await;
}

async fn gate_17_capture_only(path: Path) {
    let wire = WireAdapter::launch(Plan::default(), false, false).await;
    let capture = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let caps = capture.register().await;
    assert_eq!(caps.surface.kind, SurfaceKind::ExternalCapture);
    assert!(!caps.operations.act && !caps.action_admission);
    capture.observe(caps.client_scope).await;
    let denied = capture
        .host
        .submit(
            Some(GrantOwner::Mcp),
            envelope(&capture.host.status().await.unwrap()),
            click(1),
        )
        .await;
    assert!(
        matches!(denied, Ok(SubmissionOutcome::Rejected(_)) | Err(_)),
        "{denied:?}"
    );
    assert_eq!(wire.count("dispatch"), 0);
    capture.close().await;
}

async fn gate_17_mcp_confirmation_unavailable_contract(path: Path) {
    let io = Arc::new(Harness::default());
    let rig = Rig::start(
        path,
        app(ExecutionMode::StepConfirm),
        io.clone(),
        io.clone(),
        Arc::new(deskdive::overlay::NoopOverlay::new()),
        models(&io),
    )
    .await;
    let dispatcher = deskdive::mcp::Dispatcher::new(&*rig.host);
    let observe = dispatcher
        .dispatch(mcp_tool(1, "desktop_observe", serde_json::json!({})))
        .await
        .unwrap();
    assert_eq!(observe["result"]["isError"], false);
    let reply = timeout(WAIT, dispatcher.dispatch(mcp_tool(2, "desktop_act", serde_json::json!({"action":{"click":{"target":{"point":{"x":0.5,"y":0.5}},"button":"left","count":1}}})))).await.unwrap().unwrap();
    let data = &reply["result"]["structuredContent"];
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(data["status"], "failed", "{reply}");
    assert_eq!(data["code"], "confirmation_unavailable", "{reply}");
    assert_eq!(data["review_required"], true);
    assert_eq!(data["executed"], false);
    assert_eq!(data["retryable"], false);
    dispatcher.retire().await;
    rig.close().await;
}

async fn gate_18_stalled_subscriber_isolation(path: Path) {
    let rig = Rig::native(path, app(ExecutionMode::Standard)).await;
    let reader = rig.register().await.client_scope;
    let client = rig.register().await.client_scope;
    let cursor = overflow(&rig, reader).await;
    // No reader progress before execution and takeover. Both are measured by
    // independent bounded requests, with no event delivery handshake.
    assert!(matches!(
        timeout(Duration::from_secs(1), rig.submit(click(1)))
            .await
            .unwrap(),
        SubmissionOutcome::Applied { .. }
    ));
    let host = rig.host.clone();
    let header = envelope(&host.status().await.unwrap());
    let job = tokio::spawn(async move {
        host.submit(
            Some(GrantOwner::Mcp),
            header,
            Update::Ready(Action::Text("slow".into())),
        )
        .await
    });
    until(|| rig.io.trace.lock().unwrap().contains(&"holding")).await;
    rig.io.physical(key("a"));
    timeout(Duration::from_millis(300), job)
        .await
        .expect("stalled subscriber delayed takeover")
        .unwrap()
        .ok();
    assert_eq!(rig.host.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(rig.io.applied.lock().unwrap().len(), 1);
    assert!(rig.io.trace.lock().unwrap().contains(&"release"));
    let events = rig.events(reader, cursor).await;
    assert_gap(&events, cursor);
    assert!(
        rig.facts(client)
            .await
            .iter()
            .any(|f| matches!(f, Fact::Intervention { .. }))
    );
    rig.close().await;
}

async fn gate_19_external_no_native_input(path: Path) {
    let wire = WireAdapter::launch(Plan::default(), true, false).await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let client = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    assert!(matches!(
        submitted(
            rig.request(act(
                client,
                2,
                view.source,
                ExternalAction::Update(click(1))
            ))
            .await
        ),
        SubmissionOutcome::Applied { .. }
    ));
    assert_eq!(wire.count("effect"), 1);
    let next = rig.observe(client).await;
    wire.plan(&Plan {
        fault: Fault::Disconnect,
        ..Default::default()
    });
    let response = rig
        .host
        .external()
        .unwrap()
        .request(act(
            client,
            3,
            next.source,
            ExternalAction::Update(click(1)),
        ))
        .await;
    wire.wait("disconnected").await;
    assert!(
        matches!(
            response,
            Err(_) | Ok(ExternalReply::Result(RequestState::Refused(_)))
        ) || matches!(response, Ok(ExternalReply::Result(RequestState::Submitted(ref reply))) if matches!(reply.outcome, SubmissionOutcome::Rejected(_) | SubmissionOutcome::Applied { verification: deskdive::host::Assessment::Unavailable(_), .. })),
        "{response:?}"
    );
    assert_eq!(wire.count("effect"), 2);
    assert_eq!(wire.desktop.native_attempts(), 0);
    assert!(rig.io.applied.lock().unwrap().is_empty());
    rig.close().await;
}

async fn gate_20_fixed_gestures_only(path: Path) {
    let wire = WireAdapter::launch(Plan::default(), true, false).await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let caps = rig.register().await;
    assert!(!caps.text_entry && !caps.surface.gestures.text);
    let client = caps.client_scope;
    rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    for (n, action) in [
        Update::Ready(Action::Text("literal text".into())),
        Update::Ready(Action::Key {
            chord: vec!["Invoke('action')".into()],
        }),
        Update::SemanticAction {
            intent: "invoke".into(),
            target: "action".into(),
            expected_effect: "test".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        let result = rig
            .host
            .external()
            .unwrap()
            .request(act(
                client,
                n as u64 + 2,
                view.source,
                ExternalAction::Update(action),
            ))
            .await;
        assert!(
            match &result {
                Err(_) | Ok(ExternalReply::Result(RequestState::Refused(_))) => true,
                Ok(ExternalReply::Result(RequestState::Submitted(reply))) =>
                    matches!(reply.outcome, SubmissionOutcome::Rejected(_)),
                _ => false,
            },
            "{result:?}"
        );
    }
    assert_eq!(wire.count("dispatch"), 0);
    for value in [
        serde_json::json!({"invoke":{"method":"anything"}}),
        serde_json::json!({"text":{"command":"anything"}}),
    ] {
        assert!(serde_json::from_value::<deskdive::surface::SurfaceGesture>(value).is_err());
    }
    assert_eq!(wire.desktop.native_attempts(), 0);
    rig.close().await;
}

async fn gate_21_dropped_duplicate_reordered_adapter_replies(path: Path) {
    let wire = WireAdapter::launch(
        Plan {
            fault: Fault::DroppedReply,
            ..Default::default()
        },
        true,
        false,
    )
    .await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let client = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    let request = act(client, 2, view.source, ExternalAction::Update(click(1)));
    let host = rig.host.clone();
    let copy = request.clone();
    let job = tokio::spawn(async move { host.external().unwrap().request(copy).await });
    wire.wait("effect").await;
    assert!(matches!(
        rig.request(request.clone()).await,
        ExternalReply::Result(RequestState::InFlight(_))
    ));
    job.abort();
    wire.plan(&Plan {
        now_ms: 100,
        fault: Fault::DuplicateReply,
        ..Default::default()
    });
    let result = settled(&rig, client, 2).await;
    assert!(
        matches!(&result, RequestState::Submitted(reply) if matches!(reply.outcome, SubmissionOutcome::Applied { .. }))
    );
    assert_eq!(rig.request(request).await, ExternalReply::Result(result));
    assert_eq!(wire.count("dispatch"), 1);
    assert_eq!(wire.count("effect"), 1);
    let next = rig.observe(client).await;
    wire.plan(&Plan {
        now_ms: 100,
        fault: Fault::ReorderedReply,
        ..Default::default()
    });
    let result = submitted(
        rig.request(act(
            client,
            3,
            next.source,
            ExternalAction::Update(click(1)),
        ))
        .await,
    );
    assert!(matches!(result, SubmissionOutcome::Applied { .. }));
    let facts = rig.facts(client).await;
    let effects: Vec<_> = facts
        .iter()
        .filter(|f| {
            matches!(
                f,
                Fact::ActuationSettled {
                    application: Some(ApplicationDisposition::Applied),
                    dispatch: DispatchDisposition::Dispatched,
                    ..
                }
            )
        })
        .collect();
    assert_eq!(effects.len(), 2);
    assert_eq!(wire.count("effect"), 2);
    rig.close().await;
}

async fn gate_22_stop_or_redirect_during_hold(path: Path) {
    for fault in [Fault::PendingPress, Fault::Held, Fault::Releasing] {
        for redirect in [false, true] {
            let wire = WireAdapter::launch(
                Plan {
                    fault,
                    ..Default::default()
                },
                true,
                false,
            )
            .await;
            let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
            let client = rig.register().await.client_scope;
            let origin = rig.begin(client, 1).await;
            let view = rig.observe(client).await;
            let host = rig.host.clone();
            let job = tokio::spawn(async move {
                host.external()
                    .unwrap()
                    .request(act(client, 2, view.source, hold()))
                    .await
            });
            wire.wait(if fault == Fault::PendingPress {
                "press_pending"
            } else {
                "held"
            })
            .await;
            let mut early_release = None;
            if fault == Fault::Releasing {
                let ExternalReply::Result(RequestState::InFlight(step)) = rig
                    .request(R::GetResult {
                        client,
                        request_id: RequestId(2),
                    })
                    .await
                else {
                    panic!("Hold missing")
                };
                let host = rig.host.clone();
                early_release = Some(tokio::spawn(async move {
                    host.external()
                        .unwrap()
                        .request(R::Release {
                            client,
                            request_id: RequestId(3),
                            step,
                        })
                        .await
                }));
                wire.wait("release_pending").await;
            }
            let host = rig.host.clone();
            let owner = rig.owner.clone();
            let interruption = tokio::spawn(async move {
                if redirect {
                    owner
                        .command("inspect a different panel".into())
                        .await
                        .map_err(deskdive::host::HostError::from)
                } else {
                    host.stop().await
                }
            });
            wire.wait("release").await;
            // Complete any late down/release after revocation on the adapter's
            // virtual clock, independent of the Owner's real deadline.
            wire.plan(&Plan {
                now_ms: 100,
                fault: Fault::Normal,
                ..Default::default()
            });
            timeout(WAIT, interruption).await.unwrap().unwrap().unwrap();
            timeout(WAIT, job).await.unwrap().unwrap().ok();
            if let Some(task) = early_release {
                timeout(WAIT, task).await.unwrap().unwrap().ok();
            }
            wire.wait("up").await;
            assert_eq!(
                wire.count("down"),
                wire.count("up"),
                "{fault:?}, redirect={redirect}"
            );
            assert_eq!(wire.desktop.native_attempts(), 0);
            assert_eq!(wire.count("effect"), 1);
            if redirect {
                assert!(rig.facts(client).await.iter().any(|f| matches!(f, Fact::Intervention { kind: InterventionKind::Superseded { retired_origin, .. }, .. } if retired_origin.turn_id == origin.turn_id)));
            } else {
                assert_eq!(
                    rig.host.status().await.unwrap().state,
                    SessionState::Terminated
                );
            }
            rig.close().await;
        }
    }
}

async fn gate_23_failed_rollback_blocks_new_effects(path: Path) {
    let wire = WireAdapter::launch(
        Plan {
            fault: Fault::FailedRelease,
            ..Default::default()
        },
        true,
        false,
    )
    .await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let client = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    let host = rig.host.clone();
    let job = tokio::spawn(async move {
        host.external()
            .unwrap()
            .request(act(client, 2, view.source, hold()))
            .await
    });
    wire.wait("down").await;
    let host = rig.host.clone();
    let release =
        tokio::spawn(async move { host.external().unwrap().request(R::ReleaseAll).await });
    wire.wait("release_failed").await;
    timeout(WAIT, release).await.unwrap().unwrap().ok();
    timeout(WAIT, job).await.unwrap().unwrap().ok();
    let facts = rig.facts(client).await;
    assert!(facts.iter().any(|f| matches!(f, Fact::ActuationSettled { held_inputs, .. } | Fact::InputStateChanged { held_inputs, .. } if held_inputs.state == HeldInputState::ReleasePending && (held_inputs.keys > 0 || held_inputs.unresolved > 0))), "failed release must remain tracked: {facts:?}");
    assert_eq!(
        rig.host.status().await.unwrap().supervision.unwrap().hold,
        deskdive::control::HoldState::ReleasePending
    );
    let _ = rig.host.resume().await;
    let fresh = rig.observe(client).await;
    assert!(fresh.source.observation_id > view.source.observation_id);
    if !rig
        .host
        .status()
        .await
        .unwrap()
        .supervision
        .unwrap()
        .external_working
    {
        rig.begin(client, 3).await;
    }
    let result = rig
        .host
        .external()
        .unwrap()
        .request(act(
            client,
            4,
            fresh.source,
            ExternalAction::Update(click(1)),
        ))
        .await;
    assert!(
        !matches!(result, Ok(ExternalReply::Result(RequestState::Submitted(reply))) if matches!(reply.outcome, SubmissionOutcome::Applied { .. }))
    );
    assert_eq!(wire.count("dispatch"), 1);
    wire.plan(&Plan {
        now_ms: 100,
        ..Default::default()
    });
    let _ = rig.host.external().unwrap().request(R::ReleaseAll).await;
    wire.wait("up").await;
    assert_eq!(wire.count("down"), wire.count("up"));
    rig.close().await;
}

async fn gate_24_mid_effect_adapter_loss_uncertain(path: Path) {
    let wire = WireAdapter::launch(
        Plan {
            fault: Fault::Disconnect,
            ..Default::default()
        },
        true,
        false,
    )
    .await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let client = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    let host = rig.host.clone();
    let job = tokio::spawn(async move {
        host.external()
            .unwrap()
            .request(act(client, 2, view.source, hold()))
            .await
    });
    wire.wait("disconnected").await;
    timeout(WAIT, job).await.unwrap().unwrap().ok();
    assert_eq!(wire.count("effect"), 1);
    assert_eq!(wire.count("down"), wire.count("up"));
    let facts = rig.facts(client).await;
    assert!(facts.iter().any(|f| matches!(f, Fact::ActuationSettled { dispatch: DispatchDisposition::Uncertain, application: Some(ApplicationDisposition::Unknown), held_inputs, .. } if held_inputs.state == HeldInputState::Unknown || (held_inputs.state == HeldInputState::ReleasePending && held_inputs.unresolved > 0))), "lost adapter must preserve uncertainty: {facts:?}");
    assert_eq!(wire.desktop.native_attempts(), 0);
    assert_eq!(rig.host.status().await.unwrap().grant_owner, None);
    rig.close().await;
}

const BINDING: deskdive::surface::SurfaceBindingRef = deskdive::surface::SurfaceBindingRef {
    surface_id: 7,
    binding_generation: 1,
};
fn seq(sequence: u64) -> FrameSequence {
    FrameSequence {
        stream_generation: 1,
        sequence,
    }
}
fn rgb(sequence: u64) -> deskdive::surface::frame::LocalFrame {
    adapter::frame(BINDING, sequence, 1, &Plan::default())
}
fn repeat(sequence: u64, base: u64) -> deskdive::surface::frame::LocalFrame {
    adapter::frame(
        BINDING,
        sequence,
        1,
        &Plan {
            format: FrameFormat::Rept,
            repeat_base: Some(base),
            ..Default::default()
        },
    )
}

#[test]
fn gate_25_bounded_frame_congestion_and_independent_recipient() {
    let budget = FrameBudget::default();
    let mut stalled = FrameChannel::new(budget.clone());
    let mut live = FrameChannel::new(budget.clone());
    let bytes = rgb(1).payload.len();
    stalled.decode(&adapter::frame_record(&rgb(1))).unwrap();
    assert_eq!(stalled.take_next().unwrap().unwrap().metadata.frame, seq(1));
    for number in 2..=220 {
        let record = adapter::frame_record(&rgb(number));
        let skipped = stalled.decode(&record).unwrap();
        assert_eq!(
            skipped,
            (number > 2).then(|| FrameAck::Skipped(seq(number - 1)))
        );
        assert_eq!(stalled.mailbox().in_flight, Some(seq(1)));
        assert_eq!(
            stalled.mailbox().successor.as_ref().unwrap().metadata.frame,
            seq(number)
        );
        assert!(stalled.take_next().unwrap().is_none());
        assert!(budget.used() <= 2 * bytes);
        live.decode(&record).unwrap();
        assert_eq!(
            live.take_next().unwrap().unwrap().metadata.frame,
            seq(number)
        );
        live.acknowledge(FrameAck::Delivered(seq(number))).unwrap();
    }
    assert_eq!(stalled.skipped(), 218);
    stalled.acknowledge(FrameAck::Delivered(seq(1))).unwrap();
    assert_eq!(
        stalled.take_next().unwrap().unwrap().metadata.frame,
        seq(220)
    );
    stalled.acknowledge(FrameAck::Delivered(seq(220))).unwrap();
    assert_eq!(budget.used(), 0);
}

async fn gate_25_stalled_tap_and_live_host_observations(path: Path) {
    use deskdive::surface::ConnectionScope;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (rig, _, _) = tap_rig(path).await;
    let client = rig.register().await.client_scope;
    let mut tap = fixtures::tap::connect(rig.client.endpoint(), ConnectionScope::FrameTap).await;
    let budget = FrameBudget::default();
    let mut stalled = FrameChannel::new(budget.clone());
    stalled.decode(&read_tap_record(&mut tap).await).unwrap();
    let first = stalled.take_next().unwrap().unwrap();
    let id = first.metadata.frame;
    assert_eq!(id.sequence, 1);

    // Withhold the wire ACK. The tap cannot send another frame, but the
    // foreground client on this same desktop must still get fresh pictures.
    let before = rig.observe(client).await;
    assert_eq!(before.source.surface_id, first.metadata.binding.surface_id);
    assert!(
        timeout(Duration::from_millis(100), tap.read_u8())
            .await
            .is_err()
    );
    let after = rig.observe(client).await;
    assert!(after.source.observation_id > before.source.observation_id);

    // Resume the transport while the receiver still holds the first frame.
    // Its mailbox may retain only the latest of the arriving successors.
    let frame = |sequence| FrameSequence { sequence, ..id };
    for number in 2..=5 {
        let ack = rmp_serde::to_vec_named(&FrameAck::Delivered(frame(number - 1))).unwrap();
        tap.write_u32(ack.len() as u32).await.unwrap();
        tap.write_all(&ack).await.unwrap();
        let skipped = stalled.decode(&read_tap_record(&mut tap).await).unwrap();
        assert_eq!(
            skipped,
            (number > 2).then(|| FrameAck::Skipped(frame(number - 1)))
        );
        assert_eq!(stalled.mailbox().in_flight, Some(id));
        assert!(stalled.take_next().unwrap().is_none());
        assert_eq!(budget.used(), 2 * first.payload.len());
    }
    assert_eq!(stalled.skipped(), 3);
    stalled.acknowledge(FrameAck::Delivered(id)).unwrap();
    assert_eq!(
        stalled.take_next().unwrap().unwrap().metadata.frame,
        frame(5)
    );
    stalled.acknowledge(FrameAck::Delivered(frame(5))).unwrap();
    assert_eq!(budget.used(), 0);
    rig.close().await;
}

#[test]
fn gate_26_repeat_missing_skipped_retired_base_requires_full_frame() {
    let mut channel = FrameChannel::new(Default::default());
    let decode = |channel: &mut FrameChannel, frame| channel.decode(&adapter::frame_record(&frame));
    assert_eq!(
        decode(&mut channel, repeat(2, 1)),
        Err(FrameError::FullFrameRequired)
    );
    assert_eq!(channel.acknowledged_base(), None);
    decode(&mut channel, rgb(1)).unwrap();
    channel.take_next().unwrap().unwrap();
    assert_eq!(
        decode(&mut channel, repeat(2, 1)),
        Err(FrameError::FullFrameRequired)
    );
    channel.acknowledge(FrameAck::Skipped(seq(1))).unwrap();
    assert_eq!(
        decode(&mut channel, repeat(2, 1)),
        Err(FrameError::FullFrameRequired)
    );
    decode(&mut channel, rgb(2)).unwrap();
    channel.take_next().unwrap().unwrap();
    channel.acknowledge(FrameAck::Delivered(seq(2))).unwrap();
    let valid = repeat(3, 2);
    let record = adapter::frame_record(&valid);
    assert_eq!(&record[record.len() - 4..], b"REPT");
    channel.decode(&record).unwrap();
    channel.take_next().unwrap().unwrap();
    channel.acknowledge(FrameAck::Delivered(seq(3))).unwrap();
    assert_eq!(channel.acknowledged_base(), Some(seq(2)));
    channel.retire();
    assert_eq!(
        decode(&mut channel, repeat(4, 2)),
        Err(FrameError::FullFrameRequired)
    );
    assert!(channel.take_next().unwrap().is_none());
    decode(&mut channel, rgb(4)).unwrap();
    assert!(channel.take_next().unwrap().is_some());
}

async fn gate_27_formats_and_region_mapping(path: Path) {
    for three in [false, true] {
        let wire = WireAdapter::launch(
            Plan {
                three_regions: three,
                ..Default::default()
            },
            true,
            false,
        )
        .await;
        let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
        let caps = rig.register().await;
        assert_eq!(caps.surface.regions, adapter::regions(three));
        let client = caps.client_scope;
        let first = rig.observe(client).await;
        assert_eq!(first.source_bounds, adapter::BOUNDS);
        assert_eq!(first.source_raster, (adapter::WIDTH, adapter::HEIGHT));
        assert_eq!(first.regions, caps.surface.regions);
        let mut scaled = observe(client);
        if let R::Observe { max_size, .. } = &mut scaled {
            *max_size = Some((360, 180));
        }
        let ExternalReply::Image {
            result: ObserveResult::Full(image),
            viewport,
        } = rig.request(scaled).await
        else {
            panic!("scaled view unavailable")
        };
        let size = image::load_from_memory(&image.image).unwrap().dimensions();
        assert_eq!(viewport.delivered_raster, size);
        assert!(size.0 <= 360 && size.1 <= 180);
        assert_eq!(viewport.source_raster, first.source_raster);
        assert_eq!(viewport.regions, first.regions);
        let mut revision = first.layout_revision;
        for format in [FrameFormat::I420, FrameFormat::Jpeg] {
            revision += 1;
            wire.plan(&Plan {
                format,
                three_regions: three,
                layout_revision: revision,
                ..Default::default()
            });
            let ExternalReply::Image {
                result: ObserveResult::Full(image),
                viewport,
            } = rig.request(observe(client)).await
            else {
                panic!("format {format:?} failed")
            };
            let raster = image::load_from_memory(&image.image).unwrap().to_rgb8();
            assert!(raster.get_pixel(100, adapter::HEIGHT / 4)[0] < 100);
            assert!(raster.get_pixel(1000, adapter::HEIGHT / 4)[0] > 160);
            assert_eq!(viewport.layout_revision, revision);
            assert!(viewport.source.observation_id > first.source.observation_id);
        }
        assert_eq!(wire.desktop.native_attempts(), 0);
        rig.close().await;
    }
}

async fn gate_27_seam_layout_revision_and_adr_0006_rounding(path: Path) {
    let wire = WireAdapter::launch(
        Plan {
            three_regions: true,
            ..Default::default()
        },
        true,
        false,
    )
    .await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let client = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let source = rig.observe(client).await;
    let ExternalReply::Image { viewport: view, .. } = rig
        .request(R::Crop {
            client,
            source: source.source,
            roi: Rect {
                x: -239,
                y: -31,
                width: 1438,
                height: adapter::HEIGHT - 2,
            },
            max_size: Some((720, adapter::HEIGHT / 2)),
        })
        .await
    else {
        panic!("retained crop unavailable")
    };
    assert_eq!(view.source, source.source);
    assert_eq!(view.delivered_raster, (720, 7));
    assert_eq!(wire.count("capture"), 1);
    let regions = &view.regions;
    assert_eq!(regions, &source.regions);
    view.validate().unwrap();
    assert_eq!(regions.iter().filter(|r| r.contains(719, 0)).count(), 1);
    assert_eq!(
        regions
            .iter()
            .filter(|r| r.contains(720, 0))
            .collect::<Vec<_>>(),
        [&regions[1]]
    );
    assert_eq!(regions[1].source_pixel((720, 0)).unwrap(), (0, 0));
    assert_eq!(
        regions[1]
            .source_pixel((1439, adapter::HEIGHT as i32 / 2 - 1))
            .unwrap(),
        (1919, 143)
    );
    assert_eq!(
        regions[2]
            .source_pixel((720, adapter::HEIGHT as i32 / 2))
            .unwrap(),
        (0, 0)
    );
    assert_eq!(view.to_source_pixel((0, 0)).unwrap(), (-239, -31));
    assert_eq!(
        view.to_source_pixel((719, 6)).unwrap(),
        (1198, adapter::BOUNDS.y + adapter::HEIGHT as i32 - 2)
    );
    for x in 0..720 {
        let (actual, _) = view.to_source_pixel((x, 0)).unwrap();
        let ideal = -239. + f64::from(x) * 1437. / 719.;
        assert!((f64::from(actual) - ideal).abs() <= 0.5);
    }
    let mut changed = regions.clone();
    changed[1].source_width += 1;
    assert_eq!(
        view.next_layout_revision(source.source_raster, regions)
            .unwrap(),
        source.layout_revision
    );
    assert_eq!(
        view.next_layout_revision(source.source_raster, &changed)
            .unwrap(),
        source.layout_revision + 1
    );

    // Delivered pixels 359 and 360 map to opposite sides of the tile seam.
    let point = |x| Target::Point(NormPoint { x: x / 719., y: 0. });
    let mut drag = act(
        client,
        2,
        view.source,
        ExternalAction::Update(Update::Ready(Action::Drag {
            from: point(359.),
            to: point(360.),
        })),
    );
    if let R::Act { action, .. } = &mut drag {
        action.coordinates = CoordinateSpace::ViewNormalized(view.view_id);
    }
    refused(rig.request(drag).await, RefusalCode::StaleTarget);
    assert_eq!(wire.count("effect"), 0);
    rig.close().await;

    // The native fixture captures 640 × 480 desktop pixels into a 64 × 48
    // raster. Both partial edges of a retained crop must round outward.
    let rig = Rig::native(path, app(ExecutionMode::Standard)).await;
    let client = rig.register().await.client_scope;
    let source = rig.observe(client).await;
    let ExternalReply::Image { viewport, .. } = rig
        .request(R::Crop {
            client,
            source: source.source,
            roi: Rect {
                x: source.source_bounds.x + 1,
                y: source.source_bounds.y + 1,
                width: 11,
                height: 11,
            },
            max_size: None,
        })
        .await
    else {
        panic!("scaled crop unavailable")
    };
    assert_eq!(viewport.source, source.source);
    assert_eq!(
        viewport.crop,
        Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2
        }
    );
    assert_eq!(viewport.delivered_raster, (2, 2));
    rig.close().await;
}

#[tokio::test(start_paused = true)]
async fn gate_28_virtual_clock_repeat_and_heartbeat_do_not_refresh() {
    use deskdive::{
        desktop::index::{
            Freshness, ObservationIndex, ObservationScope, ObservationStamp, ProposalEvidence,
            Publication,
        },
        models::{FrameDelivery, FrameRecipient, FrameView},
    };
    let origin = Instant::now();
    let scope = ObservationScope {
        instance_id: uuid::Uuid::nil(),
        session_id: "offline",
        binding: BINDING,
    };
    let mut index = ObservationIndex::new(scope);
    let observation = ObservationRef {
        surface_id: BINDING.surface_id,
        observation_id: 1.try_into().unwrap(),
    };
    let stamp = ObservationStamp {
        observation,
        acquired_at: origin,
        bounds: adapter::BOUNDS,
        raster: (adapter::WIDTH, adapter::HEIGHT),
        topology_revision: 1,
        layout_revision: 1,
        source_revision: 1,
        scene_revision: 0,
    };
    index.publish(scope, Publication::Capture(stamp)).unwrap();
    let recipient = FrameRecipient::Client(ClientId(uuid::Uuid::nil()));
    let evidence = ProposalEvidence {
        observation,
        retained: Some(observation),
        scene_revision: 0,
        recipient,
        stream_generation: 1,
        delivery: Some(FrameDelivery {
            recipient,
            frame: seq(1),
            source: observation,
            view: FrameView::Clean,
            acknowledged_baseline: None,
        }),
        region: None,
        target_region: None,
    };
    let freshness = |now| Freshness::External {
        instance_start: origin,
        now_mono_us: now,
        frame_period_us: 66_667,
        max_age_us: Some(250_000),
    };
    assert!(index.eligible(scope, &evidence, freshness(0)).is_ok());
    for _ in 0..20 {
        tokio::time::advance(Duration::from_millis(25)).await;
        index.publish(scope, Publication::Heartbeat).unwrap();
        index.publish(scope, Publication::Repeat).unwrap();
    }
    assert_eq!(
        index.lookup(scope, observation).unwrap().acquired_at,
        origin
    );
    assert_eq!(
        index.eligible(scope, &evidence, freshness(500_000)),
        Err(RefusalCode::StreamStalled)
    );
}

async fn gate_28_frozen_external_stream(path: Path) {
    let wire = WireAdapter::launch(Plan::default(), true, false).await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let client = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let source = rig.observe(client).await;
    wire.wait("delivered").await;
    wire.plan(&Plan {
        format: FrameFormat::Rept,
        ..Default::default()
    });
    // Keep the source frozen while the transport remains healthy. Real
    // AdapterDesktop's watchdog must continue independently of capture.
    sleep(Duration::from_millis(520)).await;
    assert!(wire.count("heartbeat") >= 10);
    let repeat = rig.host.external().unwrap().request(observe(client)).await;
    let result = rig
        .host
        .external()
        .unwrap()
        .request(act(
            client,
            2,
            source.source,
            ExternalAction::Update(click(1)),
        ))
        .await;
    assert_eq!(wire.count("dispatch"), 0);
    assert_eq!(
        result.unwrap(),
        ExternalReply::Result(RequestState::Refused(RefusalCode::StreamStalled)),
        "frozen source result; repeat={repeat:?}"
    );
    rig.close().await;
}

#[test]
fn gate_29_frame_tap_revocation_discards_successor_and_repeat_base() {
    use deskdive::{
        config::PrivacySettings,
        desktop::EntryState,
        models::FrameView,
        surface::{
            ConnectionBinding, ConnectionScope,
            tap::{FrameTap, FrameTapState, TapEvidence},
        },
    };
    let peer = ConnectionBinding {
        instance_id: uuid::Uuid::nil(),
        session_id: "offline".into(),
        registration_id: ClientId(uuid::Uuid::nil()),
        surface: BINDING,
        connection_id: 1,
        scope: ConnectionScope::FrameTap,
    };
    let evidence = |entry, exclusion| {
        TapEvidence::check(
            adapter::BOUNDS,
            exclusion,
            entry,
            &PrivacySettings::default(),
            |_, _| panic!("empty privacy policy must not probe"),
        )
    };
    for cause in 0..4 {
        let budget = FrameBudget::default();
        let mut tap = FrameTap::new(budget.clone());
        assert_eq!(tap.state(), FrameTapState::Disabled);
        assert!(
            tap.subscribe(
                peer.clone(),
                evidence(EntryState::Clear, CheckResult::Matched)
            )
            .is_err()
        );
        tap.enable();
        tap.subscribe(
            peer.clone(),
            evidence(EntryState::Clear, CheckResult::Matched),
        )
        .unwrap();
        tap.enqueue(
            rgb(1),
            FrameView::Clean,
            evidence(EntryState::Clear, CheckResult::Matched),
        )
        .unwrap();
        drop(
            tap.next_record(&peer, evidence(EntryState::Clear, CheckResult::Matched))
                .unwrap()
                .unwrap(),
        );
        tap.acknowledge(&peer, FrameAck::Delivered(seq(1))).unwrap();
        tap.enqueue(
            repeat(2, 1),
            FrameView::Clean,
            evidence(EntryState::Clear, CheckResult::Matched),
        )
        .unwrap();
        match cause {
            0 => tap.on_session_state(SessionState::Reviewing),
            1 => assert!(
                tap.next_record(&peer, evidence(EntryState::Protected, CheckResult::Matched))
                    .is_err()
            ),
            2 => assert!(
                tap.next_record(&peer, evidence(EntryState::Clear, CheckResult::Unavailable))
                    .is_err()
            ),
            _ => assert!(
                tap.next_record(
                    &peer,
                    evidence(EntryState::Unavailable, CheckResult::Matched)
                )
                .is_err()
            ),
        }
        assert_eq!(tap.state(), FrameTapState::Revoked);
        assert_eq!(budget.used(), 0);
        assert!(
            tap.next_record(&peer, evidence(EntryState::Clear, CheckResult::Matched))
                .is_err()
        );
        assert!(tap.acknowledge(&peer, FrameAck::Delivered(seq(2))).is_err());
    }
}

fn start_failing_snapshot(rig: &Rig, client: ClientId) -> tokio::task::JoinHandle<()> {
    let host = rig.host.clone();
    tokio::spawn(async move {
        assert!(
            host.external()
                .unwrap()
                .request(semantic_request(client))
                .await
                .is_err()
        );
    })
}

async fn gate_10_blocked_snapshot_crash_and_protection(path: Path) {
    let (rig, provider) = semantic_rig(path).await;
    let client = rig.register().await.client_scope;
    let source = rig.observe(client).await;
    let snapshot = start_failing_snapshot(&rig, client);
    timeout(WAIT, provider.entered.notified()).await.unwrap();
    let text = Update::Ready(Action::Text("fixture text".into()));
    let blocked = timeout(Duration::from_millis(150), rig.submit(text.clone()))
        .await
        .expect("entry check queued behind snapshot");
    assert_eq!(
        blocked,
        SubmissionOutcome::Rejected(Rejection::Failed("protected_entry".into()))
    );
    snapshot.await.unwrap();
    // A timed-out follow-up entry probe must not downgrade positive protection
    // for the same binding/window, even in Standard mode without strict policy.
    provider.entry_mode.store(1, Ordering::SeqCst);
    assert_eq!(
        rig.submit(text).await,
        SubmissionOutcome::Rejected(Rejection::Failed("protected_entry".into()))
    );
    assert!(rig.io.applied.lock().unwrap().is_empty());
    sleep(Duration::from_millis(260)).await;
    provider.snapshot_mode.store(1, Ordering::SeqCst);
    let host = rig.host.external().unwrap();
    for _ in 0..2 {
        assert!(host.request(semantic_request(client)).await.is_err());
    }
    // Only the first call reaches the crashed worker. Its retry is in backoff.
    assert_eq!(provider.snapshots.load(Ordering::SeqCst), 2);
    sleep(Duration::from_millis(510)).await;
    provider.snapshot_mode.store(2, Ordering::SeqCst);
    let ExternalReply::Semantic(sample) = rig.request(semantic_request(client)).await else {
        panic!("semantic worker did not recover")
    };
    assert_eq!(sample.nodes.len(), 2);
    assert!(sample.nodes[0].protected && sample.nodes[0].name.is_none());
    assert_eq!(sample.nodes[1].id, 7);
    assert_eq!(rig.server.host().jpeg_encodes(), 1);
    assert_eq!(
        rig.host.status().await.unwrap().observation_id,
        Some(source.source.observation_id.get())
    );
    let next = rig.observe(client).await;
    assert!(next.source.observation_id > source.source.observation_id);
    rig.close().await;
}

async fn gate_30_hung_evaluator_does_not_delay_stop(path: Path) {
    let dir = tempfile::tempdir().unwrap();
    let (program, args) = adapter::worker_command(dir.path(), "hang");
    let mut config = app(ExecutionMode::Standard);
    config.policy.external = Some(ExternalPolicy { program, args });
    let rig = Rig::native(path, config).await;
    let client = rig.register().await.client_scope;
    rig.observe(client).await;
    let host = rig.host.clone();
    let header = envelope(&host.status().await.unwrap());
    let job =
        tokio::spawn(async move { host.submit(Some(GrantOwner::Mcp), header, click(1)).await });
    until(|| {
        adapter::entries(dir.path())
            .iter()
            .any(|e| e.event == "helper_entered")
    })
    .await;
    timeout(Duration::from_millis(150), rig.host.stop())
        .await
        .expect("hung evaluator delayed Owner Stop")
        .unwrap();
    assert_eq!(
        rig.host.status().await.unwrap().state,
        SessionState::Terminated
    );
    assert!(rig.io.trace.lock().unwrap().contains(&"release"));
    assert!(rig.io.applied.lock().unwrap().is_empty());
    timeout(WAIT, job).await.unwrap().unwrap().ok();
    #[cfg(unix)]
    {
        let pid = adapter::entries(dir.path())[0].pid;
        until(|| !process_running(pid)).await;
    }
    rig.close().await;
}

async fn gate_30_blocked_semantic_snapshot_does_not_delay_release(path: Path) {
    release_during_snapshot(path, None, async {}).await;
}

async fn release_during_snapshot(
    path: Path,
    worker: Option<deskdive::subprocess::HelperConfig>,
    wait_for_child: impl Future<Output = ()>,
) {
    let mut config = app(ExecutionMode::Standard);
    let duration_ms = if worker.is_some() { 1000 } else { 250 };
    config.control.max_hold_ms = duration_ms;
    let provider = Arc::new(fixtures::semantic::Provider {
        snapshot_worker: worker,
        ..Default::default()
    });
    let desktop = fake();
    let io = Arc::new(Harness::default());
    let rig = Rig::start_with_semantics(
        path,
        config,
        desktop.clone(),
        io.clone(),
        io.clone(),
        models(&io),
        Some(provider.clone()),
    )
    .await;
    let client = rig.register().await.client_scope;
    rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    let host = rig.host.clone();
    let action = ExternalAction::Hold(HoldSpec {
        inputs: HeldGroup::Button {
            button: MouseButton::Left,
            anchor: POINT,
        },
        duration_ms: duration_ms.try_into().unwrap(),
    });
    let job = tokio::spawn(async move {
        host.external()
            .unwrap()
            .request(act(client, 2, view.source, action))
            .await
    });
    until(|| !desktop.held_buttons().is_empty()).await;
    let snapshot = start_failing_snapshot(&rig, client);
    timeout(WAIT, provider.entered.notified()).await.unwrap();
    wait_for_child.await;
    assert_eq!(desktop.held_buttons(), [MouseButton::Left]);
    desktop.inject_physical(key("a"));
    timeout(Duration::from_millis(100), async {
        while !desktop.held_buttons().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("blocked snapshot delayed physical release");
    assert_eq!(rig.host.status().await.unwrap().state, SessionState::Paused);
    if provider.snapshot_worker.is_none() {
        assert!(
            !snapshot.is_finished(),
            "release must complete independently of snapshot timeout"
        );
    }
    timeout(Duration::from_millis(400), snapshot)
        .await
        .unwrap()
        .unwrap();
    timeout(WAIT, job).await.unwrap().unwrap().ok();
    rig.close().await;
}

#[cfg(unix)]
fn process_running(pid: u32) -> bool {
    // Linux containers may retain an already-dead orphan as a zombie until
    // their init reaps it. It no longer holds a pipe or executes instructions.
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.starts_with(" Z"))
    {
        return false;
    }
    // SAFETY: signal 0 probes only the fixture's own child, without signalling it.
    (unsafe { libc::kill(pid as i32, 0) }) == 0
}

#[cfg(unix)]
async fn gate_30_descendant_pipe_isolated(path: Path) {
    use deskdive::subprocess::{HelperConfig, HelperKind};
    let dir = tempfile::tempdir().unwrap();
    let mut config = HelperConfig::new(HelperKind::SemanticSnapshot, "/bin/sh".into(), 1024, 1024);
    // Explicit argv and a private temp directory. The only descendant is a
    // local sleeping fixture, intentionally inheriting the stdout pipe.
    config.args = vec![
        "-c".into(),
        "read -r request; /bin/sleep 30 & echo $! > \"$1\"; exit 0".into(),
        "fixture".into(),
        dir.path().join("descendant.pid").into_os_string(),
    ];
    let pid_file = dir.path().join("descendant.pid");
    release_during_snapshot(
        path,
        Some(config),
        until(|| std::fs::read_to_string(&pid_file).is_ok_and(|s| s.trim().parse::<u32>().is_ok())),
    )
    .await;
    let pid = std::fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    until(|| !process_running(pid)).await;
}

async fn send_prompt(rig: &Rig, client: ClientId, sequence: u64, text: String) {
    assert_eq!(
        rig.request(R::Companion {
            client,
            sequence,
            signal: CompanionSignal::SubmitPrompt { text },
        })
        .await,
        ExternalReply::Acknowledged
    );
}

async fn inference_owner(
    path: Path,
    peer: &fixtures::inference::Peer,
    duplex: bool,
) -> (
    Rig,
    ClientId,
    Arc<fixtures::inference::BrainTap>,
    fixtures::inference::Socket,
    serde_json::Value,
) {
    let io = Arc::new(Harness::default());
    let mut bundle = peer.models();
    bundle.speech = io.clone();
    bundle.motor = io.clone();
    bundle.verify = io.clone();
    bundle.decider = Arc::new(deskdive::models::NoopDecider);
    bundle.capabilities.speech_input = duplex;
    let tap = Arc::new(fixtures::inference::BrainTap::new(bundle.brain.clone()));
    bundle.brain = tap.clone();
    // A companion prompt goes through the selected Host without acquiring
    // a CLI grant, so microphone input still reaches the duplex exchange.
    let mut config = peer.app.clone();
    config.companion.enabled = true;
    config.companion.allow_prompts = true;
    let rig = Rig::start(path, config, io.clone(), io.clone(), io, bundle).await;
    let client = rig.register().await.client_scope;
    let ((), (ws, setup)) = tokio::join!(
        send_prompt(&rig, client, 1, "describe the draft".into()),
        peer.accept(),
    );
    (rig, client, tap, ws, setup)
}

async fn gate_03_local_duplex_without_tools(path: Path) {
    use deskdive::{
        audio::{AudioBackend, heard_prefix},
        models::{
            BrainEvent, BrainInput, OutputId, PlaybackKey, PlaybackPrecision,
            brain::{InteractiveCapabilities, history::EpochId},
        },
    };
    use fixtures::inference::{Dialect, Peer, audio, image, read, send};
    let peer = Peer::new(Dialect::OpenAi, false).await;
    let (rig, _, tap, mut ws, setup) = inference_owner(path, &peer, true).await;
    assert!(setup["tools"].is_null() || setup["tools"].as_array().is_some_and(Vec::is_empty));
    assert!(peer.models().capabilities.brain_video && peer.models().capabilities.brain_audio_input);
    let mut saw_image = false;
    loop {
        let value = read(&mut ws).await;
        saw_image |= image(&value);
        if value["type"] == "response.create" {
            break;
        }
    }
    assert!(saw_image);
    send(
        &mut ws,
        serde_json::json!({"type":"response.created","response":{"id":"voice"}}),
    )
    .await;
    send(&mut ws, serde_json::json!({"type":"response.output_audio.delta","response_id":"voice","delta":"AQD//w=="})).await;
    until(|| rig.io.trace.lock().unwrap().contains(&"play")).await;
    until(|| !rig.io.microphones.lock().unwrap().is_empty()).await;
    let mic = rig.io.microphones.lock().unwrap().last().unwrap().clone();
    mic.unbounded_send(vec![2048; 4800]).unwrap();
    let message = read(&mut ws).await;
    assert!(
        audio(&message) || message["type"] == "response.cancel",
        "local duplex audio did not progress: {message}"
    );
    send(
        &mut ws,
        serde_json::json!({"type":"input_audio_buffer.speech_started"}),
    )
    .await;
    until(|| {
        tap.events()
            .iter()
            .any(|e| matches!(e, BrainEvent::Interrupted))
    })
    .await;
    until(|| rig.io.trace.lock().unwrap().contains(&"flush")).await;
    assert!(
        tap.inputs()
            .iter()
            .any(|input| matches!(input, BrainInput::Audio(_)))
    );
    assert_eq!(rig.io.playback_precision(), PlaybackPrecision::Unknown);
    let position = heard_prefix(
        PlaybackKey {
            epoch: EpochId(1),
            output_id: OutputId(1),
        },
        4800,
        rig.io.playback_position(),
    );
    assert_eq!(
        (position.precision, position.samples),
        (PlaybackPrecision::Unknown, 0)
    );
    let caps = InteractiveCapabilities {
        vision: true,
        audio_input: true,
        audio_output: true,
        tools: false,
        ..Default::default()
    };
    assert!(
        caps.validate(false, false, PlaybackPrecision::Unknown)
            .is_ok()
    );
    assert!(
        caps.validate(true, false, PlaybackPrecision::Unknown)
            .is_err()
    );
    assert!(
        caps.validate(false, true, PlaybackPrecision::Unknown)
            .is_err()
    );
    // A server lacking tools cannot smuggle a click through an unsolicited call.
    peer.tool_click(&mut ws, "forbidden").await;
    sleep(Duration::from_millis(50)).await;
    assert!(rig.io.applied.lock().unwrap().is_empty());
    assert!(
        !tap.events()
            .iter()
            .any(|event| matches!(event, BrainEvent::Update { .. }))
    );
    rig.close().await;
}

#[test]
fn gate_13_220_mixed_events_keep_append_only_prefix() {
    use deskdive::{
        context::{BudgetAction, SessionContext, TaskRecord},
        control::{ExecutionEpoch, ProposalOrigin, StepRef, VerificationDisposition},
        models::{CapabilityRole, brain::history::AnchorKind},
    };
    let mut context = SessionContext::default();
    context
        .pin(AnchorKind::Constraint, "keep the draft local")
        .unwrap();
    let mut projection = context
        .http_projection(ExecutionMode::Standard, 1000, 64 * 1024)
        .unwrap();
    let epoch = projection.prompt_epoch();
    let prefix = projection.snapshot().clone();
    let verdict = |turn_id: u64| match turn_id % 4 {
        0 => VerificationDisposition::Confirmed,
        1 => VerificationDisposition::Contradicted,
        2 => VerificationDisposition::Uncertain,
        _ => VerificationDisposition::Unavailable,
    };
    for turn_id in 1..=110 {
        let text = format!("request-{turn_id:03} {}", "x".repeat(32));
        assert!(
            !context
                .commit_turn(turn_id, &text, "settled")
                .requires_socket_rotation()
        );
        let mut task = TaskRecord::new(
            StepRef {
                origin: ProposalOrigin {
                    session_id: "offline".into(),
                    epoch: ExecutionEpoch(1),
                    generation_id: turn_id,
                    turn_id,
                },
                proposal_id: turn_id,
                step_index: 0,
            },
            Effect::DesktopInput,
        );
        task.dispatch = Some(DispatchDisposition::Dispatched);
        task.verification = Some(verdict(turn_id));
        context.record_task(task);
        let prior = projection.committed().to_vec();
        projection.prepare(&context, ExecutionMode::Standard);
        projection.append_turn(&context, text.into_bytes());
        assert_eq!(projection.prompt_epoch(), epoch);
        assert_eq!(projection.snapshot(), &prefix);
        assert_eq!(&projection.committed()[..prior.len()], prior);
    }
    assert!(context.local_evictions > 0);
    assert_eq!(context.tasks.len(), SessionContext::MAX_TASKS);
    for task in &context.tasks {
        assert_eq!(task.dispatch, Some(DispatchDisposition::Dispatched));
        assert_eq!(task.verification, Some(verdict(task.step.origin.turn_id)));
    }
    let live = context
        .handover(CapabilityRole::Brain, ExecutionMode::Standard)
        .live;
    for (task, outcome) in context.tasks.iter().rev().zip(live.tasks.iter().rev()) {
        assert_eq!(outcome.dispatch, task.dispatch);
        assert_eq!(outcome.verification, task.verification);
    }
    assert_eq!(
        context
            .handover(CapabilityRole::Brain, ExecutionMode::Standard)
            .live
            .pins
            .entries()
            .len(),
        1
    );
    assert_eq!(
        BudgetAction::connection_lifetime(Duration::ZERO, None, true),
        BudgetAction::DrainConnection
    );
}

#[tokio::test]
async fn gate_13_healthy_socket_and_one_granted_goaway_rotation() {
    use deskdive::models::{BrainEvent, BrainInput};
    use fixtures::inference::{Dialect, Peer, Standalone, read, send};
    let peer = Peer::new(Dialect::Gemini, true).await;
    let mut client = Standalone::open(&peer);
    let (mut ws, setup) = peer.accept().await;
    let BrainEvent::EpochStarted {
        connection_id,
        prompt_epoch,
    } = client.next().await
    else {
        panic!("expected epoch")
    };
    for turn in 0..110 {
        // 220 committed input/output events, more than the local fold budget.
        let text = format!("operator-{turn:03} {}", "x".repeat(30));
        client.offer(BrainInput::Text(text.clone()));
        assert_eq!(read(&mut ws).await["realtimeInput"]["text"], text);
        send(&mut ws, serde_json::json!({"serverContent":{"modelTurn":{"parts":[{"text":format!("assistant-{turn:03}")}]},"turnComplete":true}})).await;
        assert_eq!(
            client.next().await,
            BrainEvent::TextDelta(format!("assistant-{turn:03}"))
        );
        assert_eq!(client.next().await, BrainEvent::Finished);
    }
    assert!(
        timeout(Duration::from_millis(30), peer.listener.accept())
            .await
            .is_err(),
        "local history eviction rotated a healthy socket"
    );
    send(&mut ws, serde_json::json!({"goAway":{"timeLeft":"10s"}})).await;
    let BrainEvent::BarrierReady(rotation) = client.next().await else {
        panic!("GoAway must offer a drain")
    };
    assert_eq!(rotation.connection_id, connection_id);
    assert_eq!(rotation.prompt_epoch, prompt_epoch);
    assert!(
        timeout(Duration::from_millis(30), peer.listener.accept())
            .await
            .is_err(),
        "rotation lacked Owner grant"
    );
    client.offer(BrainInput::RotateEpoch(rotation));
    let (_next, replacement) = peer.accept().await;
    let BrainEvent::EpochStarted {
        connection_id: new_connection,
        prompt_epoch: new_epoch,
    } = client.next().await
    else {
        panic!("replacement epoch missing")
    };
    assert_ne!(new_connection, connection_id);
    assert_ne!(new_epoch, prompt_epoch);
    let prefix = replacement["systemInstruction"].to_string();
    assert!(
        prefix.contains("operator-109") && prefix.contains("assistant-109"),
        "handover lost the latest committed turn: {prefix}"
    );
    assert_eq!(replacement["tools"], setup["tools"]);
    assert!(
        timeout(Duration::from_millis(30), peer.listener.accept())
            .await
            .is_err()
    );
}

async fn gate_14_reload_during_owner_turn(path: Path) {
    use deskdive::{
        config::MemoryStore,
        daemon::{DaemonIpc, IpcRequest, IpcResponse},
        models::{BrainEvent, BrainInput, brain::history::EpochRotationReason},
    };
    use fixtures::inference::{Dialect, Peer, read, send};

    // Both reload paths read the process-wide config directory.
    const CHILD: &str = "DESKDIVE_LOOPBACK_RELOAD_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        let dir = tempfile::tempdir().unwrap();
        let test = std::thread::current();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.name().unwrap(), "--test-threads=1", "-q"])
            .env(CHILD, dir.path())
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    assert_eq!(std::env::home_dir().unwrap().as_os_str(), home);
    let store = MemoryStore::new(
        deskdive::config::default_config_dir().unwrap(),
        &Default::default(),
    )
    .unwrap();
    for earlier in [false, true] {
        let mut peer = Peer::new(Dialect::Gemini, false).await;
        peer.app.memory.enabled = true;
        let initial = store
            .replace(store.load().unwrap().revision, "old reference")
            .unwrap();
        peer.app.memory.snapshot = Some(initial.clone());
        let (rig, client, tap, mut ws, setup) = inference_owner(path, &peer, true).await;
        assert!(
            setup["systemInstruction"]
                .to_string()
                .contains("old reference")
        );
        assert_eq!(
            read(&mut ws).await["realtimeInput"]["text"],
            "describe the draft"
        );
        if earlier {
            send(&mut ws, serde_json::json!({"serverContent":{"outputTranscription":{"text":"earlier reply"},"turnComplete":true}})).await;
            timeout(WAIT, async {
                while rig.host.status().await.unwrap().state != SessionState::Listening {
                    sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("first turn did not commit");
            send_prompt(&rig, client, 2, "late prompt".into()).await;
            loop {
                let packet = read(&mut ws).await;
                if let Some(text) = packet["realtimeInput"]["text"].as_str() {
                    assert_eq!(text, "late prompt");
                    break;
                }
            }
        }
        store.replace(initial.revision, "new reference").unwrap();
        match path {
            Path::Local => rig.owner.reload_memory().await.unwrap(),
            Path::Ipc => assert!(matches!(
                rig.client.request(IpcRequest::MemoryReload).await.unwrap(),
                IpcResponse::Memory { entries, .. } if entries == ["new reference"]
            )),
        }
        until(|| {
            tap.inputs().iter().any(|i| {
                matches!(i,
                    BrainInput::FlushEpoch { rotation, replacement }
                        if rotation.reason == EpochRotationReason::MemoryReloaded
                            && replacement.summary.is_empty() != earlier
                )
            })
        })
        .await;
        assert_eq!(
            rig.host.status().await.unwrap().state,
            SessionState::Running
        );
        send(
            &mut ws,
            serde_json::json!({"serverContent":{
                "inputTranscription":{"text":"unrelated microphone transcript"},
                "outputTranscription":{"text":"late reply"},"turnComplete":true
            }}),
        )
        .await;
        let (_next, setup) = peer.accept().await;
        assert!(tap.events().iter().any(|e| matches!(e,
            BrainEvent::InputTranscript(text) if text == "unrelated microphone transcript"
        )));
        let prefix = setup["systemInstruction"].to_string();
        for text in ["new reference", "describe the draft", "late reply"] {
            assert_eq!(prefix.matches(text).count(), 1, "{prefix}");
        }
        for text in ["earlier reply", "late prompt"] {
            assert_eq!(
                prefix.matches(text).count(),
                usize::from(earlier),
                "{prefix}"
            );
        }
        assert!(!prefix.contains("old reference"), "{prefix}");
        assert!(
            !prefix.contains("unrelated microphone transcript"),
            "{prefix}"
        );
        rig.close().await;
    }
}

#[test]
fn gate_14_memory_only_reload_empty_and_nonempty_context() {
    use deskdive::{
        config::{MemoryRevision, MemorySnapshot},
        context::SessionContext,
        models::brain::history::AnchorKind,
    };
    for empty in [true, false] {
        let mut context = SessionContext::default();
        context.pin(AnchorKind::Fact, "anchor stays").unwrap();
        context.commit_turn(1, "old prompt", "old reply");
        let summary = if empty {
            String::new()
        } else {
            context.conversation.summary()
        };
        context.begin_flush();
        let memory = MemorySnapshot {
            profile: Default::default(),
            revision: MemoryRevision(2),
            text: "new durable reference".into(),
        };
        context.reload_memory(Some(memory.clone())).unwrap();
        context.commit_turn(2, "late commit unique", "late result unique");
        context.commit_turn(2, "microphone duplicate must not overwrite", "");
        context.finish_flush(&summary);
        // Duplicate drain acknowledgement must be harmless.
        context.finish_flush(&summary);
        let final_summary = context.conversation.summary();
        assert_eq!(final_summary.matches("late commit unique").count(), 1);
        assert_eq!(final_summary.matches("late result unique").count(), 1);
        assert!(final_summary.contains("old prompt"));
        assert!(!final_summary.contains("microphone duplicate"));
        assert_eq!(context.memory, Some(memory));
        assert_eq!(context.pins[0].text, "anchor stays");
    }
}

#[tokio::test]
async fn gate_14_standalone_empty_and_nonempty_drain_replacement() {
    use deskdive::{
        config::EpochSnapshot,
        models::{
            BrainEvent, BrainInput,
            brain::{EpochRotation, history::EpochRotationReason},
        },
    };
    use fixtures::inference::{Dialect, Peer, Standalone, read, send};
    for empty in [false, true] {
        let peer = Peer::new(Dialect::Gemini, false).await;
        let mut client = Standalone::open(&peer);
        let (mut ws, _) = peer.accept().await;
        let BrainEvent::EpochStarted {
            connection_id,
            prompt_epoch,
        } = client.next().await
        else {
            panic!()
        };
        client.offer(BrainInput::Text("initial prompt unique".into()));
        read(&mut ws).await;
        send(&mut ws, serde_json::json!({"serverContent":{"modelTurn":{"parts":[{"text":"initial reply unique"}]},"turnComplete":true}})).await;
        assert!(matches!(client.next().await, BrainEvent::TextDelta(_)));
        assert_eq!(client.next().await, BrainEvent::Finished);
        client.offer(BrainInput::Text("late prompt unique".into()));
        read(&mut ws).await;
        let rotation = EpochRotation {
            connection_id,
            prompt_epoch,
            reason: EpochRotationReason::MemoryReloaded,
        };
        client.offer(BrainInput::FlushEpoch {
            rotation,
            replacement: Arc::new(EpochSnapshot {
                execution_mode: ExecutionMode::Standard,
                anchors: Default::default(),
                summary: if empty {
                    String::new()
                } else {
                    "user: initial prompt unique — assistant: initial reply unique".into()
                },
                memory: None,
            }),
        });
        client.offer(BrainInput::Audio(vec![1, 2]));
        assert!(fixtures::inference::audio(&read(&mut ws).await));
        send(&mut ws, serde_json::json!({"serverContent":{"modelTurn":{"parts":[{"text":"late reply unique"}]},"turnComplete":true}})).await;
        assert!(matches!(client.next().await, BrainEvent::TextDelta(_)));
        assert_eq!(client.next().await, BrainEvent::Finished);
        let BrainEvent::BarrierReady(offer) = client.next().await else {
            panic!("flush did not drain")
        };
        assert_eq!(offer, rotation);
        client.offer(BrainInput::RotateEpoch(offer));
        let (_next, setup) = peer.accept().await;
        let prefix = setup["systemInstruction"].to_string();
        assert_eq!(
            prefix.matches("late prompt unique").count(),
            1,
            "empty={empty}: {prefix}"
        );
        assert_eq!(
            prefix.matches("late reply unique").count(),
            1,
            "empty={empty}: {prefix}"
        );
        assert_eq!(
            prefix.matches("initial prompt unique").count(),
            1,
            "empty={empty}: {prefix}"
        );
    }
}

async fn gate_16_delayed_frame_ordering(path: Path) {
    use deskdive::models::{BrainEvent, BrainInput, FrameView};
    use fixtures::inference::{Dialect, Peer, audio, continuation, image, read, send};
    for dialect in [Dialect::Gemini, Dialect::OpenAi, Dialect::Qwen] {
        let peer = Peer::new(dialect, true).await;
        let (rig, _, tap, mut ws, _) = inference_owner(path, &peer, false).await;
        let is_gemini = dialect == Dialect::Gemini;
        if dialect == Dialect::Qwen {
            tap.inject(BrainInput::Audio(vec![1, 2]));
        }
        let mut saw_image = false;
        let mut saw_trigger = is_gemini;
        while !saw_image || !saw_trigger {
            let packet = read(&mut ws).await;
            saw_image |= image(&packet);
            saw_trigger |= packet["type"] == "response.create";
        }
        until(|| tap.events().iter().any(|e| matches!(e, BrainEvent::FrameReceipt { delivery, .. } if delivery.view == FrameView::Clean))).await;
        tap.freeze_frames();
        rig.io.pixel.store(200, Ordering::SeqCst);
        if !is_gemini {
            send(
                &mut ws,
                serde_json::json!({"type":"response.created","response":{"id":"response-1"}}),
            )
            .await;
        }
        peer.tool_click(&mut ws, "c").await;
        until(|| tap.inputs().iter().any(|input| matches!(input, BrainInput::ToolResult { command_id, .. } if command_id == "c"))).await;
        until(|| tap.deferred().is_some()).await;
        assert_eq!(rig.io.applied.lock().unwrap().len(), 1);
        if !is_gemini {
            let packet = read(&mut ws).await;
            assert_eq!(packet["item"]["call_id"], "c");
        }
        tap.inject(BrainInput::Audio(vec![1, 2]));
        assert!(
            audio(&read(&mut ws).await),
            "microphone stalled behind post-action frame"
        );
        assert!(
            timeout(Duration::from_millis(30), ws.next()).await.is_err(),
            "{dialect:?} continued before acknowledged clean frame"
        );
        tap.release_frames();
        let packet = read(&mut ws).await;
        assert!(
            image(&packet),
            "{dialect:?}: expected post-action image, got {packet}"
        );
        assert!(continuation(&read(&mut ws).await, dialect));
        assert_eq!(rig.io.applied.lock().unwrap().len(), 1);
        rig.close().await;
    }
}

async fn gate_16_unchanged_frame_and_local_first_barge_in(path: Path) {
    use deskdive::models::{BrainEvent, BrainInput};
    use fixtures::inference::{Dialect, Peer, continuation, image, read, send};
    for barge_in in [false, true] {
        let peer = Peer::new(Dialect::OpenAi, true).await;
        let (rig, _, tap, mut ws, _) = inference_owner(path, &peer, true).await;
        let mut saw_image = false;
        loop {
            let packet = read(&mut ws).await;
            saw_image |= image(&packet);
            if packet["type"] == "response.create" {
                break;
            }
        }
        assert!(saw_image);
        tap.freeze_frames();
        send(
            &mut ws,
            serde_json::json!({"type":"response.created","response":{"id":"response-1"}}),
        )
        .await;
        peer.tool_click(&mut ws, "c").await;
        until(|| tap.inputs().iter().any(|input| matches!(input, BrainInput::ToolResult { command_id, .. } if command_id == "c"))).await;
        assert_eq!(read(&mut ws).await["item"]["call_id"], "c");
        until(|| tap.deferred().is_some()).await;
        if barge_in {
            rig.io.trace.lock().unwrap().clear();
            send(
                &mut ws,
                serde_json::json!({"type":"input_audio_buffer.speech_started"}),
            )
            .await;
            until(|| {
                tap.events()
                    .iter()
                    .any(|event| matches!(event, BrainEvent::Interrupted))
            })
            .await;
            until(|| rig.io.trace.lock().unwrap().contains(&"release")).await;
            tap.release_frames();
            let until = Instant::now() + Duration::from_millis(80);
            while let Ok(Some(Ok(message))) = tokio::time::timeout_at(until, ws.next()).await {
                if let Ok(text) = message.into_text() {
                    let packet: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert!(
                        !continuation(&packet, Dialect::OpenAi),
                        "stale dependent response revived: {packet}"
                    );
                }
            }
        } else {
            tap.release_frames();
            let packet = read(&mut ws).await;
            assert!(
                continuation(&packet, Dialect::OpenAi),
                "unchanged baseline must continue without another upload: {packet}"
            );
            until(|| tap.events().iter().any(|e| matches!(e, BrainEvent::FrameReceipt { delivery, .. } if delivery.acknowledged_baseline.is_some()))).await;
        }
        assert_eq!(rig.io.applied.lock().unwrap().len(), 1);
        rig.close().await;
    }
}

#[tokio::test]
async fn gate_09_ipc_nonce_cannot_rebind_after_restart_at_same_endpoint() {
    let mut rig = Rig::native(Path::Ipc, app(ExecutionMode::Standard)).await;
    let caps = rig.register().await;
    let old = rig.host.clone();
    let endpoint = rig.client.endpoint().to_owned();
    let client = rig.client.clone();
    rig.begin(caps.client_scope, 1).await;
    rig.shutdown().await;
    let restarted = Rig::native(Path::Local, app(ExecutionMode::Standard)).await;
    let listener = deskdive::daemon::spawn_ipc_server(&endpoint, restarted.server.clone()).unwrap();
    let new_host = deskdive::host::IpcHost::attach(client)
        .await
        .unwrap()
        .unwrap();
    let ExternalReply::Registered(next) = fixtures::call(&new_host, R::RegisterClient).await else {
        panic!("replacement registration")
    };
    assert_ne!(next.instance_id, caps.instance_id);
    let stale = old
        .external()
        .unwrap()
        .request(R::BeginTurn {
            client: caps.client_scope,
            request_id: RequestId(2),
        })
        .await;
    assert!(
        stale.is_err(),
        "old IpcHost accepted replacement nonce: {stale:?}"
    );
    assert!(restarted.io.applied.lock().unwrap().is_empty());
    restarted.server.cancellation_token().cancel();
    timeout(WAIT, listener).await.unwrap().unwrap().unwrap();
    restarted.close().await;
}

async fn gate_12_active_hint_invalidated_by_new_topology(path: Path) {
    let (rig, desktop, client, hint) = pointing_rig(path).await;
    rig.request(R::Companion {
        client,
        sequence: 1,
        signal: CompanionSignal::PointerHint(hint.clone()),
    })
    .await;
    until(|| rig.io.pointer_hint.lock().unwrap().is_some()).await;
    desktop
        .set_monitors(vec![monitor("replacement", 0)])
        .unwrap();
    rig.observe(client).await;
    assert!(
        rig.host
            .external()
            .unwrap()
            .request(R::Companion {
                client,
                sequence: 2,
                signal: CompanionSignal::PointerHint(hint)
            })
            .await
            .is_err()
    );
    // The obsolete cue must disappear as part of revalidation/repaint, rather
    // than remaining visible until the original hint's one-second expiry.
    assert!(rig.io.pointer_hint.lock().unwrap().is_none());
    assert!(desktop.recorded().is_empty());
    rig.close().await;
}

async fn gate_26_bad_repeat_recovers_with_full_frame(path: Path) {
    let wire = WireAdapter::launch(
        Plan {
            format: FrameFormat::Rept,
            repeat_base: Some(999),
            ..Default::default()
        },
        true,
        false,
    )
    .await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let client = rig.register().await.client_scope;
    let unavailable = rig.host.external().unwrap().request(observe(client)).await;
    assert!(
        unavailable.is_err(),
        "unknown Repeat base published an image: {unavailable:?}"
    );
    assert_eq!(rig.host.status().await.unwrap().observation_id, None);
    let binding = wire.desktop.binding();
    wire.plan(&Plan::default());
    // Rejection requests a new full frame. The existing binding must remain
    // usable, and the rejected repeat must never become evidence.
    let recovered = rig.host.external().unwrap().request(observe(client)).await;
    let Ok(ExternalReply::Image {
        result: ObserveResult::Full(_),
        viewport,
    }) = recovered
    else {
        panic!("full frame required after missing Repeat base: {recovered:?}")
    };
    assert_eq!(binding.reference.surface_id, viewport.source.surface_id);
    rig.close().await;
}

#[tokio::test(start_paused = true)]
async fn gate_28_real_repeat_preserves_sample_time() {
    let _clock = fixtures::VirtualClock::start();
    let wire = WireAdapter::launch(Plan::default(), true, false).await;
    let first = wire.desktop.observe(Default::default()).await.unwrap();
    wire.wait("delivered").await;
    wire.plan(&Plan {
        format: FrameFormat::Rept,
        ..Default::default()
    });
    let repeated = wire.desktop.observe(Default::default()).await.unwrap();
    assert_eq!(repeated.observation_id, first.observation_id);
    assert_eq!(repeated.captured_at, first.captured_at);
    assert!(Arc::ptr_eq(&repeated.frame, &first.frame));
}

async fn tap_rig(
    path: Path,
) -> (
    Rig,
    Arc<fixtures::semantic::Provider>,
    Arc<fixtures::semantic::Native>,
) {
    use deskdive::desktop::semantic::SemanticCoordinator;
    let provider = Arc::new(fixtures::semantic::Provider::default());
    provider.entry_mode.store(2, Ordering::SeqCst);
    let io = Arc::new(Harness::default());
    let desktop = Arc::new(fixtures::semantic::Native {
        io: io.clone(),
        semantics: Arc::new(SemanticCoordinator::new(provider.clone())),
        exclusion: true.into(),
    });
    let mut config = app(ExecutionMode::StepConfirm);
    config.frame_tap.enabled = true;
    let mut rig = Rig::start(
        path,
        config,
        desktop.clone(),
        io.clone(),
        io.clone(),
        models(&io),
    )
    .await;
    rig.listen();
    (rig, provider, desktop)
}

async fn read_tap_record(tap: &mut (impl tokio::io::AsyncRead + Unpin)) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    timeout(WAIT, async {
        let len = tap.read_u32().await.unwrap() as usize;
        assert!(
            len <= deskdive::surface::frame::MAX_PAYLOAD_BYTES
                + deskdive::surface::frame::MAX_METADATA_BYTES
                + 6
        );
        let mut bytes = vec![0; len + 4];
        bytes[..4].copy_from_slice(&(len as u32).to_be_bytes());
        tap.read_exact(&mut bytes[4..]).await.unwrap();
        bytes
    })
    .await
    .expect("eligible sharing must deliver a clean frame")
}

async fn gate_29_live_tap_revoked_on_review_or_evidence_loss(path: Path) {
    use deskdive::{overlay::FrameTapState, surface::ConnectionScope};
    use tokio::io::AsyncReadExt;
    for cause in 0..3 {
        let (rig, provider, desktop) = tap_rig(path).await;
        let mut tap =
            fixtures::tap::connect(rig.client.endpoint(), ConnectionScope::FrameTap).await;
        let mut channel = FrameChannel::new(Default::default());
        let record = read_tap_record(&mut tap).await;
        channel.decode(&record).unwrap();
        assert_eq!(
            channel.take_next().unwrap().unwrap().format,
            FrameFormat::Rgb3
        );
        assert_eq!(
            *rig.tap_hud.as_ref().unwrap().state.lock().unwrap(),
            FrameTapState::Sharing
        );
        assert_eq!(rig.host.status().await.unwrap().observation_id, None);
        // Deliberately omit the ACK. Protection/review revocation must wake a
        // stream waiting for it and discard any subsequent queued pixels.
        match cause {
            0 => assert!(matches!(
                rig.submit(click(1)).await,
                SubmissionOutcome::Reviewing(_)
            )),
            1 => provider.entry_mode.store(0, Ordering::SeqCst),
            _ => desktop.exclusion.store(false, Ordering::SeqCst),
        }
        let mut byte = [0; 1];
        let closed = timeout(Duration::from_millis(500), tap.read(&mut byte))
            .await
            .expect("tap remained open after loss of evidence");
        assert!(
            matches!(closed, Ok(0) | Err(_)),
            "a queued pixel crossed revoked sharing: {closed:?}"
        );
        until(|| *rig.tap_hud.as_ref().unwrap().state.lock().unwrap() == FrameTapState::Revoked)
            .await;
        assert_ne!(
            rig.host
                .status()
                .await
                .unwrap()
                .supervision
                .unwrap()
                .frame_tap,
            FrameTapState::Sharing
        );
        rig.close().await;
    }
}

#[tokio::test(start_paused = true)]
async fn gate_16_clean_ack_barrier_rejects_tap_and_retired_response() {
    use deskdive::{
        control::{ExecutionEpoch, ProposalOrigin, StepRef},
        models::{
            ConnectionId, ExchangeRef, FrameDelivery, FrameRecipient, FrameView,
            PendingVisualContinuation, ResponseBinding, brain::history::EpochId,
        },
    };
    let now = Instant::now();
    let origin = ProposalOrigin {
        session_id: "offline".into(),
        epoch: ExecutionEpoch(1),
        turn_id: 1,
        generation_id: 1,
    };
    let exchange = ExchangeRef {
        connection_id: ConnectionId(1),
        prompt_epoch: EpochId(1),
        stream_turn: 1,
        exchange_id: 1,
    };
    let binding = ResponseBinding {
        exchange,
        origin: origin.clone(),
    };
    let source = ObservationRef {
        surface_id: 7,
        observation_id: 2.try_into().unwrap(),
    };
    let step = StepRef {
        origin,
        proposal_id: 1,
        step_index: 0,
    };
    let continuation = PendingVisualContinuation::new(
        step,
        exchange,
        source,
        1,
        now,
        now + Duration::from_secs(3),
    );
    let ack = FrameDelivery {
        recipient: FrameRecipient::Inference(exchange),
        frame: seq(2),
        source,
        view: FrameView::Clean,
        acknowledged_baseline: None,
    };
    for wrong in [
        FrameDelivery {
            recipient: FrameRecipient::FrameTap(ClientId(uuid::Uuid::nil())),
            ..ack
        },
        FrameDelivery {
            view: FrameView::Decorated,
            ..ack
        },
        FrameDelivery {
            frame: seq(1),
            ..ack
        },
    ] {
        assert!(
            !continuation
                .ready(now, &binding, 1, seq(2), Some(wrong), None)
                .unwrap()
        );
    }
    assert!(
        continuation
            .ready(now, &binding, 1, seq(2), Some(ack), None)
            .unwrap()
    );
    let mut active = Some(binding.clone());
    let mut pending = Some(continuation.clone());
    assert!(binding.retire(&mut active, &mut pending));
    assert!(active.is_none() && pending.is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        continuation.ready(Instant::now(), &binding, 1, seq(2), Some(ack), None),
        Err(RefusalCode::FrameDeliveryTimeout)
    );
}

async fn gate_13_owner_warm_continuity(path: Path) {
    use deskdive::models::{BrainEvent, BrainInput};
    use fixtures::inference::{Dialect, Peer, read, send};
    let peer = Peer::new(Dialect::Gemini, false).await;
    let (rig, client, tap, mut ws, _) = inference_owner(path, &peer, true).await;
    for turn in 0..110 {
        let prompt = if turn == 0 {
            "describe the draft".into()
        } else {
            format!("operator-{turn:03} {}", "x".repeat(30))
        };
        if turn != 0 {
            send_prompt(&rig, client, turn + 1, prompt.clone()).await;
        }
        loop {
            let packet = read(&mut ws).await;
            if let Some(text) = packet["realtimeInput"]["text"].as_str() {
                assert_eq!(text, prompt);
                break;
            }
        }
        send(&mut ws, serde_json::json!({"serverContent":{"modelTurn":{"parts":[{"text":format!("assistant-{turn:03}")}]},"turnComplete":true}})).await;
        timeout(WAIT, async {
            loop {
                if rig.host.status().await.unwrap().state == SessionState::Listening {
                    break;
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("Owner failed to settle the committed turn");
    }
    assert_eq!(
        tap.events()
            .iter()
            .filter(|e| matches!(e, BrainEvent::EpochStarted { .. }))
            .count(),
        1
    );
    assert_eq!(
        tap.events()
            .iter()
            .filter(|e| matches!(e, BrainEvent::Finished))
            .count(),
        110
    );
    assert_eq!(
        tap.inputs()
            .iter()
            .filter(|i| matches!(i, BrainInput::Text(_)))
            .count(),
        110
    );
    send(&mut ws, serde_json::json!({"goAway":{"timeLeft":"10s"}})).await;
    let (_next, setup) = peer.accept().await;
    until(|| {
        tap.events()
            .iter()
            .filter(|e| matches!(e, BrainEvent::EpochStarted { .. }))
            .count()
            == 2
    })
    .await;
    assert_eq!(
        tap.inputs()
            .iter()
            .filter(|i| matches!(i, BrainInput::RotateEpoch(_)))
            .count(),
        1
    );
    let summary = setup["systemInstruction"].to_string();
    assert_eq!(summary.matches("operator-109").count(), 1, "{summary}");
    assert_eq!(summary.matches("assistant-109").count(), 1, "{summary}");
    assert!(
        rig.facts(client)
            .await
            .iter()
            .all(|f| !matches!(f, Fact::ActuationSettled { .. }))
    );
    rig.close().await;
}

async fn gate_10_external_semantic_only_never_falls_back_to_pixels(path: Path) {
    let wire = WireAdapter::launch(Plan::default(), false, false).await;
    let rig = external_rig(path, &wire, ExecutionMode::Standard, false).await;
    let caps = rig.register().await;
    assert!(!caps.operations.semantic_only);
    assert!(
        rig.host
            .external()
            .unwrap()
            .request(semantic_request(caps.client_scope))
            .await
            .is_err()
    );
    assert_eq!(wire.count("capture"), 0);
    assert_eq!(rig.host.status().await.unwrap().observation_id, None);
    rig.observe(caps.client_scope).await;
    assert_eq!(wire.count("capture"), 1);
    rig.close().await;
}

async fn gate_03_tool_free_unsolicited_click_refused(path: Path) {
    use deskdive::models::BrainEvent;
    use fixtures::inference::{Dialect, Peer, read, send};
    let peer = Peer::new(Dialect::OpenAi, false).await;
    let (rig, _, tap, mut ws, _) = inference_owner(path, &peer, false).await;
    loop {
        if read(&mut ws).await["type"] == "response.create" {
            break;
        }
    }
    let mut events = rig.owner.events().await.unwrap();
    send(
        &mut ws,
        serde_json::json!({"type":"response.created","response":{"id":"response-1"}}),
    )
    .await;
    peer.tool_click(&mut ws, "forbidden-active-call").await;
    let error = timeout(WAIT, async {
        loop {
            if let deskdive::control::SessionEvent::Error(message) = events.recv().await.unwrap() {
                break message;
            }
        }
    })
    .await
    .expect("tool-free route must reject an unsolicited active tool call");
    assert!(error.contains("Structured tools unavailable"), "{error}");
    assert!(
        !tap.events()
            .iter()
            .any(|e| matches!(e, BrainEvent::Update { .. }))
    );
    assert!(rig.io.applied.lock().unwrap().is_empty());
    rig.close().await;
}
