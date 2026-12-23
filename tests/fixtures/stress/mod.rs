pub mod metrics;

mod schedule;

use crate::{
    fixtures::{
        self, Path as HostPath, Rig, WAIT, act, click,
        inference::{self, Dialect, Peer},
        until,
    },
    support::{Events, Harness, envelope},
};
use deskdive::{
    config::{AppConfig, ExternalSurfaceSettings, SurfaceSource},
    control::{
        DispatchDisposition, ExecutionMode, HeldGroup, HeldInputState, HeldInputs, HeldKeys,
        HoldSpec, HoldState, PauseCause, RefusalCode, SessionState, StepRef,
    },
    desktop::{
        Capabilities, CaptureRequest, CheckResult, DesktopBackend, DesktopError, FakeDesktop,
        InputEvent, InputKind, MonitorInfo, MouseButton, Observation, Primitive, Receipt, Rect,
        TargetBinding, TextEntryEvidence, WindowGeometry, WindowIdentity, WindowInfo,
    },
    host::{
        ExternalAction, ExternalReply, ExternalRequest as R, RequestId, RequestState,
        SubmissionOutcome, SurfaceCapabilities,
    },
    models::motor,
    session_events::{SessionEventStream, SessionFact as Fact},
    surface::{
        AdapterSettlement, ConnectionBinding, ConnectionScope, Dispatch, ExternalActuator,
        GestureSet, SurfaceBinding, SurfaceBindingRef, SurfaceKind, external::ExternalSurface,
        frame::FrameFormat,
    },
};
use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use schedule::Burst;
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Control,
    Http500,
    StreamDrop,
    FocusSteal,
    DestroyWindow,
    BeforeWrite,
    LateReceipt,
    Saturated,
    ControllerDrop,
}
use Fault::*;

// Three independent native coordinate spaces including negative origins and
// odd raster sizes. Scale is monitor metadata, not an extra coordinate offset.
const POSITIONS: [(i32, i32, u32, u32, f64); 3] = [
    (0, 0, 160, 100, 1.0),
    (-241, 23, 241, 151, 1.5),
    (320, -200, 320, 200, 2.0),
];

// Delegate to the real FakeDesktop driver. Gate only the fault edges, leaving
// preflight, target binding, input ledger and the independent up path intact.
struct Desktop {
    driver: FakeDesktop,
    inputs: Events<InputEvent>,
    seen: Arc<AtomicU64>,
    fault: Fault,
    captures: AtomicU64,
    pause_at: AtomicU64,
    entered: Notify,
    resume: Notify,
    downs: AtomicU64,
    failed_ups: AtomicU64,
    surface: Option<ExternalSurface>,
    queued: Mutex<Option<Box<dyn FnOnce() -> bool + Send>>>,
}

impl Desktop {
    fn new(app: &mut AppConfig, fault: Fault, position: usize) -> Self {
        let (x, y, width, height, scale_factor) = POSITIONS[position];
        let bounds = Rect {
            x,
            y,
            width,
            height,
        };
        let driver = FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "primary".into(),
            bounds,
            scale_factor,
            primary: true,
            work_area: None,
        }])
        .unwrap();
        driver.set_active_window(Some(Self::window("editor", bounds)));
        let surface = (fault == BeforeWrite).then(|| {
            let settings = ExternalSurfaceSettings {
                program: "test".into(),
                args: vec![],
                allow_control: true,
                allow_text: false,
            };
            app.surface.source = SurfaceSource::External;
            app.surface.external = Some(settings.clone());
            ExternalSurface::attach(
                tempfile::tempfile().unwrap(),
                SurfaceBindingRef {
                    surface_id: 7,
                    binding_generation: 1,
                },
                SurfaceCapabilities {
                    kind: SurfaceKind::ExternalControl,
                    binding_generation: 1,
                    gestures: GestureSet {
                        hold: true,
                        ..Default::default()
                    },
                    max_hold_ms: 1000,
                    frame_formats: vec![FrameFormat::Rgb3],
                    regions: vec![],
                },
                &settings,
                1000,
            )
            .unwrap()
        });
        Self {
            driver,
            inputs: Default::default(),
            seen: Default::default(),
            fault,
            captures: Default::default(),
            pause_at: Default::default(),
            entered: Notify::new(),
            resume: Notify::new(),
            downs: Default::default(),
            failed_ups: Default::default(),
            surface,
            queued: Default::default(),
        }
    }

    fn window(id: &str, bounds: Rect) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            app: Some("Editor".into()),
            title: "Draft".into(),
            bounds: Some(bounds),
            editable: Some(true),
        }
    }
    fn effects(&self) -> (u64, usize) {
        (self.downs.load(SeqCst), self.driver.recorded().len())
    }
    fn takeover(&self) {
        self.inputs.push(InputEvent {
            source: deskdive::desktop::InputSource::Physical,
            kind: fixtures::key("a"),
            at: tokio::time::Instant::now(),
            server_time_ms: None,
        });
    }
    fn assert_clear(&self) {
        assert!(self.driver.held_keys().is_empty());
        assert!(self.driver.held_buttons().is_empty());
        assert!(self.driver.held_inputs().unwrap().clear());
    }
}

impl DesktopBackend for Desktop {
    fn capabilities(&self) -> Capabilities {
        self.driver.capabilities()
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        let seen = self.seen.clone();
        self.inputs
            .stream()
            .map(move |event| {
                if matches!(event.kind, InputKind::Motion { .. }) {
                    seen.fetch_add(1, SeqCst);
                }
                Ok(event)
            })
            .boxed()
    }
    fn binding(&self) -> SurfaceBinding {
        self.surface.as_ref().map_or_else(
            || self.driver.binding(),
            |s| SurfaceBinding {
                reference: s.binding(),
                kind: s.capabilities().kind,
            },
        )
    }
    fn external(&self) -> Option<(&ExternalSurface, &dyn ExternalActuator)> {
        self.surface
            .as_ref()
            .map(|s| (s, self as &dyn ExternalActuator))
    }
    fn source_revision(&self, id: u64) -> u64 {
        self.driver.source_revision(id)
    }
    fn layout_revision(&self, id: u64) -> Option<u64> {
        self.driver.layout_revision(id)
    }
    fn window_geometry(&self, id: u64) -> Option<WindowGeometry> {
        self.driver.window_geometry(id)
    }
    fn hit_window(&self, anchor: (i32, i32), window: &WindowIdentity) -> Option<WindowIdentity> {
        self.driver.hit_window(anchor, window)
    }
    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        self.driver.text_entry_evidence()
    }
    fn preflight<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        self.driver.preflight(target)
    }
    fn observe(&self, req: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            if self.captures.fetch_add(1, SeqCst) + 1 == self.pause_at.load(SeqCst) {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            self.driver.observe(req).await
        })
    }
    fn apply(
        &self,
        id: u64,
        p: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        assert!(
            self.surface.is_none(),
            "external action reached native driver"
        );
        self.driver.apply(id, p, token)
    }
    fn supports_hold(&self) -> bool {
        true
    }
    fn held_inputs(&self) -> Option<HeldInputs> {
        self.driver.held_inputs()
    }
    fn press_group(
        &self,
        group: HeldGroup,
        target: TargetBinding,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async move {
            assert!(self.surface.is_none());
            self.driver.press_group(group, target, token).await?;
            self.downs.fetch_add(1, SeqCst);
            self.entered.notify_one();
            if self.fault == LateReceipt {
                self.resume.notified().await;
            }
            Ok(())
        })
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async move {
            if self.fault == LateReceipt
                && self.downs.load(SeqCst) > 0
                && self
                    .failed_ups
                    .compare_exchange(0, 1, SeqCst, SeqCst)
                    .is_ok()
            {
                return Err(DesktopError::Backend("injected up failure".into()));
            }
            self.driver.release_all_inputs().await
        })
    }
}

impl ExternalActuator for Desktop {
    fn dispatch(&self, _: Dispatch) -> BoxFuture<'_, Result<AdapterSettlement, RefusalCode>> {
        panic!("suppressed Hold was written")
    }
    fn dispatch_if(
        &self,
        _: Dispatch,
        eligible: Box<dyn FnOnce() -> bool + Send>,
    ) -> BoxFuture<'_, Result<AdapterSettlement, RefusalCode>> {
        // Preserve the actual writer callback beyond cancellation of its waiter.
        assert!(self.queued.lock().unwrap().replace(eligible).is_none());
        self.entered.notify_one();
        Box::pin(std::future::pending())
    }
    fn cancel(&self, _: &StepRef) {
        panic!("cancel for an unwritten Hold")
    }
    fn release_all(&self, _: SurfaceBindingRef) -> BoxFuture<'_, Result<HeldInputs, RefusalCode>> {
        Box::pin(async { Ok(HeldInputs::default()) })
    }
}

fn hold(button: bool) -> ExternalAction {
    let inputs = if button {
        HeldGroup::Button {
            button: MouseButton::Left,
            anchor: fixtures::POINT,
        }
    } else {
        HeldGroup::Keys {
            keys: HeldKeys::One(["f2".into()]),
            modifier: None,
        }
    };
    ExternalAction::Hold(HoldSpec {
        inputs,
        duration_ms: 1000.try_into().unwrap(),
    })
}

async fn wait_hold(rig: &Rig, phase: HoldState) {
    timeout(WAIT, async {
        loop {
            let status = rig.owner.status().await.unwrap();
            if status.supervision.unwrap().hold == phase {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("waiting for {phase:?}"));
}

async fn wait_paused(rig: &Rig) {
    timeout(WAIT, async {
        while rig.owner.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("expected revocation");
}

async fn stream_drop(
    rig: &Rig,
    desktop: &Desktop,
    peer: &Peer,
    tap: &inference::BrainTap,
    burst: &mut Burst<'_>,
) {
    use inference::{image, read, send};
    let (cmd, (mut ws, _)) =
        tokio::join!(rig.owner.command("inspect the draft".into()), peer.accept());
    cmd.unwrap();
    let mut visual = false;
    loop {
        let packet = read(&mut ws).await;
        visual |= image(&packet);
        if packet["type"] == "response.create" {
            break;
        }
    }
    assert!(visual);
    tap.freeze_frames();
    send(
        &mut ws,
        serde_json::json!({"type":"response.created","response":{"id":"response-1"}}),
    )
    .await;
    peer.tool_click(&mut ws, "c").await;
    assert_eq!(read(&mut ws).await["item"]["call_id"], "c");
    until(|| tap.deferred().is_some()).await;
    assert_eq!(desktop.effects(), (0, 1));
    burst.through(750).await;
    tokio::join!(biased; burst.midpoint(), async {
        drop(ws);
        wait_paused(rig).await;
    });
    assert!(rig.owner.status().await.unwrap().error_pause);
}

async fn exercise(
    rig: &Rig,
    desktop: &Desktop,
    burst: &mut Burst<'_>,
    listener: Option<TcpListener>,
    position: usize,
) {
    let fault = desktop.fault;
    let mut controller = None;
    let client = if fault == ControllerDrop {
        let mut stream =
            fixtures::tap::connect(rig.client.endpoint(), ConnectionScope::Controller).await;
        let mut bytes = vec![0; stream.read_u32().await.unwrap() as usize];
        stream.read_exact(&mut bytes).await.unwrap();
        let binding: ConnectionBinding = rmp_serde::from_slice(&bytes).unwrap();
        controller = Some(stream);
        binding.registration_id
    } else {
        rig.register().await.client_scope
    };
    let origin = rig.begin(client, 1).await;
    let view = rig.observe(client).await;
    let (x, y, width, height, _) = POSITIONS[position];
    assert_eq!(
        view.source_bounds,
        Rect {
            x,
            y,
            width,
            height
        }
    );
    let action = match fault {
        Control | Http500 => ExternalAction::Update(crate::support::query_click("Draft tab")),
        FocusSteal => ExternalAction::Update(click(1)),
        _ => hold(fault == DestroyWindow),
    };
    let request = act(client, 2, view.source, action);
    let host = rig.host.clone();
    let mut task = tokio::spawn(async move { host.external().unwrap().request(request).await });
    match fault {
        Control | Http500 => {
            let listener = listener.unwrap();
            let (mut socket, _) = tokio::select! {
                s=listener.accept()=>s.unwrap(),
                early=&mut task=>panic!("no grounding request: {early:?}"),
            };
            let post = crate::grounding::request(&mut socket).await;
            assert!(post.body.to_string().contains("Draft tab"));
            burst.through(750).await;
            let (status, body) = if fault == Control {
                (
                    "200 OK",
                    r#"{"choices":[{"message":{"content":"{\"point\":[0.5,0.5]}"}}]}"#,
                )
            } else {
                ("500 Internal Server Error", "{}")
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            tokio::join!(biased; burst.midpoint(), async {
                socket.write_all(response.as_bytes()).await.unwrap();
                drop(socket);
                drop(listener);
            });
            let result = task.await.unwrap().unwrap();
            if fault == Control {
                assert!(
                    matches!(&result, ExternalReply::Result(RequestState::Submitted(s))
                        if matches!(s.outcome, SubmissionOutcome::Applied {..})),
                    "{result:?}"
                );
                assert_eq!(desktop.effects(), (0, 1));
                assert_eq!(
                    rig.request(R::Finish {
                        client,
                        request_id: RequestId(3),
                        turn_id: origin.turn_id
                    })
                    .await,
                    ExternalReply::Result(RequestState::Completed)
                );
                return;
            }
            assert!(
                matches!(result, ExternalReply::Result(RequestState::Refused(_)))
                    || matches!(&result, ExternalReply::Result(RequestState::Submitted(s))
                        if matches!(s.outcome, SubmissionOutcome::Rejected(_))),
                "{result:?}"
            );
            assert_eq!(desktop.effects(), (0, 0));
        }
        FocusSteal => {
            let result = task.await.unwrap().unwrap();
            let ExternalReply::Result(RequestState::Submitted(s)) = result else {
                panic!("{result:?}")
            };
            let SubmissionOutcome::Reviewing(id) = s.outcome else {
                panic!("{s:?}")
            };
            let mut results = rig.owner.review_outcomes();
            desktop
                .pause_at
                .store(desktop.captures.load(SeqCst) + 2, SeqCst);
            rig.io.confirm(id.0);
            timeout(WAIT, desktop.entered.notified())
                .await
                .expect("accepted review did not reach final capture");
            burst.through(750).await;
            tokio::join!(biased; burst.midpoint(), async {
                desktop
                    .driver
                    .set_active_window(Some(Desktop::window("thief", view.source_bounds)));
                desktop.resume.notify_one();
            });
            let (review_id, reply) = results.recv().await.unwrap();
            assert_eq!(review_id, id.0);
            assert!(
                matches!(reply, Ok(deskdive::control::ResultMsg::Failed(_))),
                "{reply:?}"
            );
            assert!(matches!(
                rig.owner.status().await.unwrap().pause_cause,
                Some(PauseCause::Review(_))
            ));
            assert_eq!(desktop.effects(), (0, 0));
        }
        _ => {
            tokio::select! {
                _=desktop.entered.notified()=>{},
                early=&mut task=>panic!("{fault:?} never armed: {early:?}"),
            }
            wait_hold(
                rig,
                if matches!(fault, BeforeWrite | LateReceipt) {
                    HoldState::Pressing
                } else {
                    HoldState::Held
                },
            )
            .await;
            burst.through(750).await;
            let trigger = async {
                match fault {
                    DestroyWindow => {
                        assert_eq!(desktop.driver.held_buttons(), [MouseButton::Left]);
                        desktop.driver.set_active_window(None);
                        timeout(
                            Duration::from_millis(300),
                            until(|| desktop.driver.held_buttons().is_empty()),
                        )
                        .await
                        .expect("target loss did not release before deadline");
                    }
                    BeforeWrite => {
                        rig.owner.pause().await.unwrap();
                        let eligible = desktop.queued.lock().unwrap().take().unwrap();
                        assert!(!eligible(), "stale queued writer acquired dispatch");
                    }
                    LateReceipt => {
                        assert_eq!(desktop.driver.held_keys().len(), 1);
                        desktop.takeover();
                        wait_hold(rig, HoldState::ReleasePending).await;
                        assert_eq!(desktop.failed_ups.load(SeqCst), 1);
                        assert_eq!(desktop.driver.held_keys().len(), 1);
                        desktop.resume.notify_one();
                    }
                    Saturated => {
                        for i in 0..4096 {
                            tracing::warn!(name:"backpressure",target:"deskdive::logging",position,index=i);
                        }
                        desktop.takeover();
                        timeout(Duration::from_millis(250), wait_paused(rig))
                            .await
                            .expect("revocation blocked by logging");
                        let status = rig.owner.status().await.unwrap();
                        assert_eq!(status.pause_cause, Some(PauseCause::PhysicalTakeover));
                        assert!(
                            status.execution_epoch > origin.epoch && status.grant_owner.is_none()
                        );
                    }
                    ControllerDrop => {
                        drop(controller.take().unwrap());
                        wait_paused(rig).await;
                        assert_eq!(
                            rig.owner.status().await.unwrap().pause_cause,
                            Some(PauseCause::ExternalInput)
                        );
                    }
                    _ => unreachable!(),
                }
            };
            tokio::join!(biased; burst.midpoint(), trigger);
            let result = task.await.unwrap();
            assert!(
                matches!(
                    result,
                    Ok(ExternalReply::Result(
                        RequestState::Refused(_) | RequestState::Submitted(_)
                    ))
                ),
                "{fault:?}: {result:?}"
            );
            wait_hold(rig, HoldState::Free).await;
            assert_eq!(desktop.downs.load(SeqCst), u64::from(fault != BeforeWrite));
        }
    }
}

fn receipt(reader: &deskdive::session_events::EventReader, fault: Fault) {
    let records = reader.read_after(0);
    let mut admitted = Vec::new();
    let mut terminal = Vec::new();
    for event in &records {
        match &event.fact {
            Fact::ActionProposed { step, .. } => admitted.push(step),
            Fact::ActuationSettled {
                step,
                dispatch,
                held_inputs,
                evidence,
                ..
            } => {
                terminal.push(step);
                match fault {
                    BeforeWrite | FocusSteal | Http500 => {
                        assert_eq!(*dispatch, DispatchDisposition::NotDispatched);
                        assert!(evidence.dispatched_against.is_none());
                    }
                    LateReceipt => {
                        assert_eq!(*dispatch, DispatchDisposition::Uncertain);
                        assert_eq!(held_inputs.state, HeldInputState::ReleasePending);
                        assert!(held_inputs.unresolved > 0);
                        let clear = (&HeldInputs::default()).into();
                        assert!(records.iter().any(|e| matches!(
                            &e.fact, Fact::InputStateChanged {step:s,held_inputs:h}
                            if s==step && *h==clear
                        )));
                    }
                    _ => assert_eq!(*dispatch, DispatchDisposition::Dispatched),
                }
                if fault != LateReceipt {
                    assert_eq!(*held_inputs, (&HeldInputs::default()).into());
                }
            }
            Fact::Gap(_) => panic!("missing settlement evidence"),
            _ => {}
        }
    }
    assert_eq!(admitted.len(), 1, "{fault:?}: {records:?}");
    assert_eq!(terminal, admitted, "{fault:?}: {records:?}");
}

async fn cycle(fault: Fault, position: usize, log: &Path) -> Duration {
    let io = Arc::new(Harness::default());
    let mut app = fixtures::app(if fault == FocusSteal {
        ExecutionMode::StepConfirm
    } else {
        ExecutionMode::Standard
    });
    let mut models = fixtures::models(&io);
    let mut listener = None;
    let mut realtime = None;
    if matches!(fault, Control | Http500) {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let profile = crate::grounding::profile(
            "openai-grounding",
            Some(format!("http://{}", socket.local_addr().unwrap())),
        );
        models.motor = motor::build(&profile, None).unwrap();
        listener = Some(socket);
    }
    if fault == StreamDrop {
        let peer = Peer::new(Dialect::OpenAi, true).await;
        app = peer.app.clone();
        let bundle = peer.models();
        let tap = Arc::new(inference::BrainTap::new(bundle.brain));
        models.capabilities = bundle.capabilities;
        models.capabilities.speech_input = false;
        models.brain = tap.clone();
        realtime = Some((peer, tap));
    }
    app.control.max_hold_ms = 1000;
    let desktop = Arc::new(Desktop::new(&mut app, fault, position));
    let mut rig = Rig::start(HostPath::Ipc, app, desktop.clone(), io.clone(), io, models).await;
    let reader = rig.owner.session_events().await.unwrap();
    let mut burst = Burst::open(&rig, &desktop).await;
    if let Some((peer, tap)) = realtime {
        stream_drop(&rig, &desktop, &peer, &tap, &mut burst).await;
    } else {
        exercise(&rig, &desktop, &mut burst, listener, position).await;
    }
    desktop.assert_clear();
    let effects = desktop.effects();
    if rig.owner.status().await.unwrap().state != SessionState::Paused {
        rig.owner.pause().await.unwrap();
    }
    let paused = rig.owner.status().await.unwrap();
    let generation = reader
        .read_after(0)
        .iter()
        .find_map(|e| match &e.fact {
            Fact::ActionProposed { step, .. } => Some(step.origin.generation_id),
            _ => None,
        })
        .expect("admitted action");
    assert!(paused.grant_owner.is_none() && paused.generation_id > generation);
    rig.owner.resume().await.unwrap();
    // Everything except the retired generation is current, including sequence.
    let current = rig.owner.status().await.unwrap();
    let mut request = envelope(&current);
    request.generation_id = generation;
    let stale = rig.owner.submit(request, click(1)).await.unwrap();
    assert!(
        matches!(&stale, deskdive::control::ResultMsg::Nack { reason,current_generation,.. }
            if reason=="Stale session or generation" && *current_generation==current.generation_id),
        "{stale:?}"
    );
    let drain = burst.finish().await;
    let clients = drain.elapsed();
    rig.shutdown().await;
    let elapsed = drain.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "{fault:?}: MCP {clients:?}, daemon {:?}",
        elapsed - clients
    );
    drop(rig);
    receipt(&reader, fault);
    let last = desktop.driver.observations().pop().expect("captured frame");
    assert_eq!(last.monitors[0].scale_factor, POSITIONS[position].4);
    desktop.assert_clear();
    assert_eq!(desktop.effects(), effects, "effect after cancellation");
    if fault == Saturated {
        metrics::assert_saturation(log, position);
    }
    elapsed
}

pub async fn matrix(level: &str) {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("active");
    let guard = metrics::install(level, &log, 1024 * 1024);
    let mut max_drain = Duration::ZERO;
    let start = Instant::now();
    let mut controls = [None; POSITIONS.len()];
    let mut rss = Vec::new();
    let mut cycles = 0;
    // Warm every raster size and the success path before measuring failures.
    // Rotate the mapping so each eight-cycle block contains all three scales.
    for (position, baseline) in controls.iter_mut().enumerate().rev() {
        timeout(Duration::from_secs(9), cycle(Control, position, &log))
            .await
            .expect("no-fault cycle");
        *baseline = metrics::current_rss();
    }
    for round in 0..POSITIONS.len() {
        for (index, fault) in [
            StreamDrop,
            Saturated,
            Http500,
            FocusSteal,
            DestroyWindow,
            BeforeWrite,
            LateReceipt,
            ControllerDrop,
        ]
        .into_iter()
        .enumerate()
        {
            let position = (round + index) % POSITIONS.len();
            println!("cycle {level} {position} {fault:?}");
            let drain = timeout(Duration::from_secs(9), cycle(fault, position, &log))
                .await
                .unwrap_or_else(|_| panic!("cycle timeout: {position} {fault:?}"));
            max_drain = max_drain.max(drain);
            cycles += 1;
            if let Some(memory) = metrics::current_rss() {
                rss.push(memory);
                assert!(
                    memory <= controls[position].unwrap() + 8192,
                    "{fault:?}: rss={rss:?}, baseline={controls:?}"
                );
            }
        }
    }
    let drain = metrics::drain(guard);
    if level == "trace" {
        assert!(log.with_extension("1").exists());
    }
    assert_eq!(cycles, 24);
    let means: Vec<_> = rss
        .as_chunks::<8>()
        .0
        .iter()
        .map(|s| s.iter().sum::<u64>() / 8)
        .collect();
    if cfg!(target_os = "linux") {
        assert_eq!(rss.len(), 24);
        assert!(means[2] <= means[0] + 2048, "growth: {rss:?}");
    }
    let report = serde_json::json!({
        "level":level, "cycles":cycles, "wall_ms":start.elapsed().as_millis(),
        "max_drain_us":max_drain.as_micros(), "log_drain_us":drain,
        "control_kib":controls, "rss_min_kib":rss.iter().min(), "rss_max_kib":rss.iter().max(),
        "block_means_kib":means
    });
    println!("C3 {report}");
}
