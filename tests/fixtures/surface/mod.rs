//! Offline acceptance harness. Both host paths reach the same Owner; the IPC
//! variant uses the real daemon listener, protocol v2 and fresh connections.
pub mod adapter;
pub mod inference;
pub mod semantic;
pub mod tap;

use crate::support::{Harness, envelope};
use deskdive::{
    config::AppConfig,
    control::{
        Action, ActionPacing, ControlConfig, ControlHandle, ExecutionMode, GrantOwner,
        ProposalOrigin, Update, start_control,
    },
    daemon::{DaemonServer, LocalIpcClient, spawn_ipc_server},
    desktop::{
        DesktopBackend, MouseButton, NormPoint, ObservationRef, ObservationViewport,
        semantic::SemanticProvider,
    },
    host::{
        ActRequest, ClientId, ExternalAction, ExternalReply, ExternalRequest as R, Host,
        HostCapabilities, IpcHost, ObserveResult, RequestId, RequestState, SubmissionOutcome,
        SubmitOptions,
    },
    models::{ModelBundle, NoopDecider, Target},
    overlay::Overlay,
    session_events::{SessionEvent, SessionFact},
    telemetry::JsonlLedger,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    task::JoinHandle,
    time::{sleep, timeout},
};

pub const WAIT: Duration = Duration::from_secs(4);
pub const POINT: NormPoint = NormPoint { x: 0.5, y: 0.5 };

#[derive(Clone, Copy, Debug)]
pub enum Path {
    Local,
    Ipc,
}

#[derive(Clone)]
pub enum LoopbackHost {
    Local(DaemonServer),
    Ipc(IpcHost),
}

impl std::ops::Deref for LoopbackHost {
    type Target = dyn Host;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Local(server) => server.host(),
            Self::Ipc(host) => host,
        }
    }
}

pub fn app(mode: ExecutionMode) -> AppConfig {
    let mut app = AppConfig::default();
    app.control.execution_mode = mode;
    app.control.pacing = ActionPacing::Fast;
    app.session_events.enabled = true;
    app
}

pub fn models(io: &Arc<Harness>) -> ModelBundle {
    ModelBundle {
        speech: io.clone(),
        brain: io.clone(),
        motor: io.clone(),
        verify: io.clone(),
        decider: Arc::new(NoopDecider),
        capabilities: io.capabilities,
    }
}

pub struct Rig {
    pub host: LoopbackHost,
    pub owner: ControlHandle,
    pub server: DaemonServer,
    pub client: Arc<LocalIpcClient>,
    pub io: Arc<Harness>,
    pub tap_hud: Option<Arc<tap::TapHud>>,
    listener: Option<JoinHandle<std::io::Result<()>>>,
    _dir: tempfile::TempDir,
}

impl Rig {
    pub async fn native(path: Path, app: AppConfig) -> Self {
        let io = Arc::new(Harness::default());
        Self::start(path, app, io.clone(), io.clone(), io.clone(), models(&io)).await
    }

    pub async fn start(
        path: Path,
        app: AppConfig,
        desktop: Arc<dyn DesktopBackend>,
        io: Arc<Harness>,
        overlay: Arc<dyn Overlay>,
        models: ModelBundle,
    ) -> Self {
        Self::start_with_semantics(path, app, desktop, io, overlay, models, None).await
    }

    pub async fn start_with_semantics(
        path: Path,
        app: AppConfig,
        desktop: Arc<dyn DesktopBackend>,
        io: Arc<Harness>,
        overlay: Arc<dyn Overlay>,
        models: ModelBundle,
        provider: Option<Arc<dyn SemanticProvider>>,
    ) -> Self {
        let config = ControlConfig::from(&app);
        let owner = timeout(
            WAIT,
            start_control(
                config,
                desktop.clone(),
                overlay.clone(),
                Some(io.clone()),
                models,
            ),
        )
        .await
        .expect("Owner startup deadline")
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tap_hud = app
            .frame_tap
            .enabled
            .then(|| Arc::new(tap::TapHud::default()));
        let server_overlay: Arc<dyn Overlay> = match &tap_hud {
            Some(hud) => hud.clone(),
            None => Arc::new(deskdive::overlay::FakeOverlay::new()),
        };
        let mut server = DaemonServer::new_with_options(
            owner.clone(),
            server_overlay,
            dir.path().join("settings.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
            None,
            None,
            None,
            Some(desktop),
        )
        .unwrap();
        if let Some(provider) = provider {
            server = server.with_semantic_provider(provider);
        }
        #[cfg(unix)]
        let endpoint = dir.path().join("run/accept.sock");
        #[cfg(windows)]
        let endpoint = std::path::PathBuf::from(format!(
            r"\\.\pipe\deskdive-accept-{}",
            uuid::Uuid::new_v4()
        ));
        let client = Arc::new(LocalIpcClient::new(endpoint));
        let listener = matches!(path, Path::Ipc)
            .then(|| spawn_ipc_server(client.endpoint(), server.clone()).unwrap());
        let host = match path {
            Path::Local => LoopbackHost::Local(server.clone()),
            Path::Ipc => LoopbackHost::Ipc(IpcHost::attach(client.clone()).await.unwrap().unwrap()),
        };
        Self {
            host,
            owner,
            server,
            client,
            io,
            tap_hud,
            listener,
            _dir: dir,
        }
    }

    pub async fn request(&self, request: R) -> ExternalReply {
        call(&*self.host, request).await
    }

    pub async fn register(&self) -> HostCapabilities {
        let ExternalReply::Registered(caps) = self.request(R::RegisterClient).await else {
            panic!("expected registration")
        };
        caps
    }

    pub async fn begin(&self, client: ClientId, id: u64) -> ProposalOrigin {
        let ExternalReply::Result(RequestState::Begun(origin)) = self
            .request(R::BeginTurn {
                client,
                request_id: RequestId(id),
            })
            .await
        else {
            panic!("expected new Turn")
        };
        origin
    }

    pub async fn observe(&self, client: ClientId) -> ObservationViewport {
        let ExternalReply::Image {
            result: ObserveResult::Full(image),
            viewport,
        } = self.request(observe(client)).await
        else {
            panic!("expected full observation")
        };
        assert!(!image.image.is_empty());
        assert_eq!(image.observation_id, viewport.source.observation_id.get());
        viewport
    }

    pub async fn submit(&self, update: Update) -> SubmissionOutcome {
        let status = self.host.status().await.unwrap();
        timeout(
            WAIT,
            self.host
                .submit(Some(GrantOwner::Mcp), envelope(&status), update),
        )
        .await
        .expect("submit deadline")
        .unwrap()
    }

    pub async fn events(&self, client: ClientId, after: u64) -> Vec<SessionEvent> {
        let ExternalReply::Events(events) =
            self.request(R::ReadSessionEvents { client, after }).await
        else {
            panic!("expected event stream")
        };
        events
    }

    pub async fn facts(&self, client: ClientId) -> Vec<SessionFact> {
        self.events(client, 0)
            .await
            .into_iter()
            .map(|event| event.fact)
            .collect()
    }

    pub async fn confirm(&self, review_id: u64) -> deskdive::control::ResultMsg {
        let mut outcomes = self.owner.review_outcomes();
        self.io.confirm(review_id);
        let (id, result) = timeout(WAIT, outcomes.recv())
            .await
            .expect("review settlement deadline")
            .unwrap();
        assert_eq!(id, review_id);
        result.unwrap()
    }

    pub async fn close(mut self) {
        self.shutdown().await;
    }

    pub fn listen(&mut self) {
        if self.listener.is_none() {
            self.listener =
                Some(spawn_ipc_server(self.client.endpoint(), self.server.clone()).unwrap());
        }
    }

    pub async fn shutdown(&mut self) {
        let _ = timeout(WAIT, self.host.stop())
            .await
            .expect("Stop deadline");
        self.server.cancellation_token().cancel();
        if let Some(task) = self.listener.take() {
            timeout(WAIT, task)
                .await
                .expect("daemon teardown deadline")
                .unwrap()
                .unwrap();
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.server.cancellation_token().cancel();
        if let Some(task) = &self.listener {
            task.abort();
        }
        // Also retire local Owners when an acceptance assertion panics.
        let owner = self.owner.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = owner.stop().await;
            });
        }
    }
}

pub async fn call(host: &dyn Host, request: R) -> ExternalReply {
    let result = timeout(
        WAIT,
        host.external()
            .expect("external interface")
            .request(request.clone()),
    )
    .await
    .unwrap_or_else(|_| panic!("request deadline: {request:?}"));
    result.unwrap_or_else(|error| panic!("{request:?}: {error}"))
}

pub fn observe(client: ClientId) -> R {
    R::Observe {
        client,
        include_image: true,
        monitor_id: None,
        roi: None,
        max_size: None,
        since_observation_id: None,
    }
}

pub fn act(client: ClientId, id: u64, observation: ObservationRef, action: ExternalAction) -> R {
    R::Act {
        client,
        request_id: RequestId(id),
        action: ActRequest {
            observation,
            coordinates: Default::default(),
            action,
            options: SubmitOptions::default(),
        },
    }
}

pub fn click(count: u8) -> Update {
    Update::Ready(Action::Click {
        target: Target::Point(POINT),
        button: MouseButton::Left,
        count,
    })
}

pub fn click_at(point: NormPoint) -> Update {
    Update::Ready(Action::Click {
        target: Target::Point(point),
        button: MouseButton::Left,
        count: 1,
    })
}

pub fn key(key: &str) -> deskdive::desktop::InputKind {
    deskdive::desktop::InputKind::Key {
        key: key.into(),
        pressed: true,
    }
}

pub async fn until(mut condition: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !condition() {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("fixture condition deadline");
}

pub async fn settled(rig: &Rig, client: ClientId, id: u64) -> RequestState {
    timeout(WAIT, async {
        loop {
            let ExternalReply::Result(state) = rig
                .request(R::GetResult {
                    client,
                    request_id: RequestId(id),
                })
                .await
            else {
                panic!("expected request state")
            };
            if !matches!(state, RequestState::Pending | RequestState::InFlight(_)) {
                return state;
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("settlement deadline")
}

/// Process-backed adapter tests share one paused Tokio clock for Owner,
/// transport, and evidence. A bounded blocking ticker inhibits Tokio's idle
/// auto-advance while real pipe/socket I/O is pending. Advancing one logical
/// millisecond per tick (without wall-time catch-up) keeps the production
/// 25/75 ms watchdog contract independent of host scheduling jitter.
pub struct VirtualClock {
    stop: Arc<std::sync::atomic::AtomicBool>,
    driver: JoinHandle<()>,
}

impl VirtualClock {
    pub fn start() -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = stop.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tokio::task::spawn_blocking(move || {
            while !shutdown.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(4));
                if tx.blocking_send(()).is_err() {
                    break;
                }
            }
        });
        let driver = tokio::spawn(async move {
            while rx.recv().await.is_some() {
                tokio::time::advance(Duration::from_millis(1)).await;
            }
        });
        Self { stop, driver }
    }
}

impl Drop for VirtualClock {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.driver.abort();
    }
}
