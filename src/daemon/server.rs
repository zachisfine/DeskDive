use super::{watch::Watcher, *};
use crate::{
    config::{
        AppConfig, MemoryProfileId, MemoryStore, UplinkKind, default_config_dir,
        persist::save_runtime_settings_patch,
    },
    control::{
        CommandOrigin, ControlError, ControlHandle, DesktopClaim, ExecutionMode,
        SessionResetOutcome, SessionResetReason, SessionState,
    },
    desktop::DesktopBackend,
    host::{ExternalHost, Host, HostError, HostObservation, LocalHost, ObserveResult},
    models::{BrainPlan, Catalog, RoutePlan},
    overlay::{
        HudOptions, Overlay,
        companion::SkinCatalog,
        panel::{PanelAction, QuickPanel},
    },
    recording::{RecordingController, RecordingError, RecordingErrorCode},
    telemetry::JsonlLedger,
};
use futures::StreamExt;
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod jobs;
mod persistent;
use jobs::Job;

#[derive(Clone)]
pub struct DaemonServer(Arc<Resident>);

struct Resident {
    host: LocalHost,
    root: PathBuf,
    active_route: Option<String>,
    overlay: Arc<dyn Overlay>,
    ledger: Arc<JsonlLedger>,
    config: PathBuf,
    profile: MemoryProfileId,
    settings: watch::Sender<RuntimeSettings>,
    updates: Mutex<Option<DesktopClaim>>,
    cancel: CancellationToken,
    instance: InstanceMetadata,
    routes: BTreeMap<String, (UplinkKind, Arc<dyn UplinkAdaptor>)>,
    job: Mutex<Option<Job>>,
    progress: std::sync::Mutex<VecDeque<jobs::JobProgress>>,
    desktop: Option<Arc<dyn DesktopBackend>>,
    frame_tap: crate::config::FrameTapSettings,
    privacy: crate::config::PrivacySettings,
    capture: crate::desktop::CaptureRequest,
    tray: Arc<dyn crate::tray::TrayHost>,
    recording: Option<RecordingController>,
    watcher: Option<Arc<Watcher>>,
    voice_device: Option<Arc<dyn crate::audio::AudioBackend>>,
    panel: std::sync::Mutex<QuickPanel>,
}

struct GrantGuard {
    id: crate::control::GrantId,
    control: ControlHandle,
}

impl Drop for GrantGuard {
    fn drop(&mut self) {
        self.control.try_release_grant(self.id);
    }
}

impl From<HostError> for Failure {
    fn from(error: HostError) -> Self {
        match error {
            HostError::Control(e) => e.into(),
            HostError::Busy(owner) => Self::Busy(owner),
            HostError::Blocked(_) => Self::Invalid("blocked"),
            HostError::Invalid(_) => Self::Invalid("invalid_request"),
            HostError::ProtocolMismatch(_) => Self::Invalid("protocol_mismatch"),
            _ => Self::Invalid("control_unavailable"),
        }
    }
}

type Response = Result<IpcResponse, Failure>;
#[derive(Debug)]
enum Failure {
    Busy(GrantOwner),
    Invalid(&'static str),
}
impl From<ControlError> for Failure {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::Busy(owner) => Self::Busy(owner),
            ControlError::Blocked(_) => Self::Invalid("blocked"),
            ControlError::InvalidRequest(_) | ControlError::InvalidRoi { .. } => {
                Self::Invalid("invalid_request")
            }
            _ => Self::Invalid("control_unavailable"),
        }
    }
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Invalid(match e.kind() {
            io::ErrorKind::NotFound => "not_found",
            io::ErrorKind::AlreadyExists => "revision_conflict",
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => "invalid_data",
            _ => "io_error",
        })
    }
}
impl From<Failure> for IpcResponse {
    fn from(error: Failure) -> Self {
        match error {
            Failure::Busy(owner) => Self::Busy { owner },
            Failure::Invalid(code) => Self::Error {
                code: code.into(),
                message: code.replace('_', " "),
            },
        }
    }
}

impl From<HostObservation> for IpcResponse {
    fn from(obs: HostObservation) -> Self {
        Self::Observation {
            observation_id: obs.observation_id,
            bounds: obs.bounds,
            image: obs.image,
            monitors: obs.monitors,
            active_window: obs.active_window,
            pointer: obs.pointer,
        }
    }
}

impl From<RecordingError> for IpcResponse {
    fn from(error: RecordingError) -> Self {
        use RecordingErrorCode::*;
        let code = match error.code {
            NoFfmpeg => "no_ffmpeg",
            CleanUnsupported => "clean_unsupported",
            DiskFull => "disk_full",
            AlreadyActive => "already_active",
            NotActive => "not_active",
            Unavailable => "unavailable",
            IoError => "io_error",
            EncoderFailed => "encoder_failed",
            PermissionDenied => "permission_denied",
        };
        Self::Error {
            code: code.into(),
            message: error.detail,
        }
    }
}

impl DaemonServer {
    /// Supply the absolute path of DeskDive's settings file, never a workspace path.
    pub fn new(
        control: ControlHandle,
        overlay: Arc<dyn Overlay>,
        config: impl Into<PathBuf>,
        app: &AppConfig,
        ledger: JsonlLedger,
    ) -> io::Result<Self> {
        Self::new_with_options(
            control,
            overlay,
            config,
            app,
            Arc::new(ledger),
            None,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_options(
        control: ControlHandle,
        overlay: Arc<dyn Overlay>,
        config: impl Into<PathBuf>,
        app: &AppConfig,
        ledger: Arc<JsonlLedger>,
        hud_override: Option<&HudOptions>,
        tray: Option<Arc<dyn crate::tray::TrayHost>>,
        claim: Option<DesktopClaim>,
        desktop: Option<Arc<dyn DesktopBackend>>,
    ) -> io::Result<Self> {
        let config = config.into();
        if !config.is_absolute() || config.file_name().is_none() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        app.validate().map_err(|_| io::ErrorKind::InvalidData)?;
        let root = default_config_dir().ok_or(io::ErrorKind::NotFound)?;
        let active_route = match RoutePlan::resolve(app, &Catalog::builtin())
            .map_err(io::Error::other)?
            .brain
        {
            BrainPlan::Disabled => None,
            BrainPlan::Remote(route) => Some(match route.model {
                Some(model) => format!("{}/{model}", route.provider_name),
                None => route.provider_name,
            }),
        };
        let mut routes = BTreeMap::new();
        for (name, cfg) in &app.uplinks {
            if cfg.enabled {
                routes.insert(name.clone(), (cfg.kind, uplink::from_config(cfg)?));
            }
        }
        let default_locale = app
            .ui
            .locale
            .as_deref()
            .and_then(crate::i18n::Locale::from_tag)
            .unwrap_or_else(crate::i18n::Locale::detect_system);
        let initial = RuntimeSettings {
            mode: app.control.execution_mode,
            pacing: app.control.pacing,
            motion_trail: app.ui.motion_trail,
            skin: hud_override.map_or_else(|| app.ui.skin.clone(), |h| h.skin.clone()),
            locale: hud_override.map_or(default_locale, |h| h.locale),
            hud_anchor: hud_override.map_or(app.ui.hud_anchor, |h| h.anchor),
            hud_style: hud_override.map_or(app.ui.hud_style, |h| h.style),
            ..Default::default()
        };
        Ok(Self(Arc::new(Resident {
            frame_tap: app.frame_tap.clone(),
            privacy: app.privacy.clone(),
            capture: crate::control::ControlConfig::from(app).capture,
            host: LocalHost::new(control).with_monitor(app.control.monitor_id.clone()),
            root,
            active_route,
            overlay,
            config,
            ledger,
            profile: app.memory.profile.clone(),
            settings: watch::channel(initial).0,
            updates: Mutex::new(claim),
            cancel: CancellationToken::new(),
            instance: InstanceMetadata {
                pid: std::process::id(),
                nonce: Uuid::new_v4(),
                protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            },
            routes,
            job: Mutex::new(None),
            progress: Default::default(),
            desktop,
            tray: tray.unwrap_or_else(|| Arc::new(crate::tray::NoopTrayHost)),
            recording: None,
            watcher: None,
            voice_device: None,
            panel: Default::default(),
        })))
    }

    /// Install the native provider on the host shared by local and IPC clients.
    pub fn with_semantic_provider(
        self,
        provider: Arc<dyn crate::desktop::semantic::SemanticProvider>,
    ) -> Self {
        let mut resident =
            Arc::into_inner(self.0).expect("attach semantic provider before sharing the server");
        resident.host = resident.host.with_semantic_provider(provider);
        Self(Arc::new(resident))
    }

    /// Attach the local operator's recorder before cloning the server.
    pub fn with_recording(mut self, controller: RecordingController) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach recording before sharing the server")
            .recording = Some(controller);
        self
    }

    pub fn with_watcher(mut self, watcher: Watcher) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach watcher before sharing the server")
            .watcher = Some(Arc::new(watcher));
        self
    }

    pub fn with_voice_device(mut self, audio: Arc<dyn crate::audio::AudioBackend>) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("attach voice device before sharing the server")
            .voice_device = Some(audio);
        self
    }

    fn watch_status(&self) -> WatchStatus {
        self.0
            .watcher
            .as_deref()
            .map_or_else(Default::default, Watcher::status)
    }

    pub fn instance(&self) -> &InstanceMetadata {
        &self.0.instance
    }
    pub fn cancellation_token(&self) -> CancellationToken {
        self.0.cancel.clone()
    }
    pub fn settings(&self) -> watch::Receiver<RuntimeSettings> {
        self.0.settings.subscribe()
    }
    pub fn host(&self) -> &LocalHost {
        &self.0.host
    }
    pub fn control(&self) -> &ControlHandle {
        self.0.host.control()
    }

    async fn acquire_grant(&self, owner: GrantOwner) -> Result<GrantGuard, Failure> {
        match self.control().acquire_grant(owner, None).await? {
            Ok(lease) => Ok(GrantGuard {
                id: lease.id,
                control: self.control().clone(),
            }),
            Err(holder) => Err(Failure::Busy(holder)),
        }
    }

    pub fn run_background(&self) -> tokio::task::JoinHandle<()> {
        let server = self.clone();
        let mut actions =
            futures::stream::select(self.0.overlay.panel_actions(), self.0.tray.actions());
        let mut tray_avail = self.0.tray.availability();
        let mut watch_tray = true;
        let mut events = self.0.overlay.events();
        let mut recording = self
            .0
            .recording
            .as_ref()
            .map(RecordingController::subscribe);
        tokio::spawn(async move {
            let Ok(mut changes) = server.control().events().await else {
                server.0.cancel.cancel();
                server.shutdown().await;
                return;
            };
            server
                .0
                .overlay
                .set_tray_availability(*tray_avail.borrow_and_update());
            let mut watched = server.0.watcher.as_deref().map(Watcher::subscribe);
            let worker = server.0.watcher.clone().map(|watcher| {
                let cancel = server.cancellation_token();
                tokio::spawn(async move { watcher.run(cancel).await })
            });
            server.refresh_panel().await;
            loop {
                tokio::select! {
                    biased;
                    _ = server.0.cancel.cancelled() => break,
                    Some(action) = actions.next() => {
                        let urgent = matches!(action, PanelAction::Stop | PanelAction::Pause | PanelAction::Quit | PanelAction::TogglePanel);
                        let target = server.clone();
                        let dispatch = async move {
                            if let IpcResponse::Error {code, ..} = target.panel_action(action).await {
                                tracing::warn!(%code, "Panel action failed");
                            }
                        };
                        if urgent {
                            dispatch.await;
                        } else {
                            tokio::spawn(dispatch);
                        }
                    }
                    res = tray_avail.changed(), if watch_tray => match res {
                        Ok(()) => {
                            server
                                .0
                                .overlay
                                .set_tray_availability(*tray_avail.borrow_and_update());
                        }
                        Err(_) => watch_tray = false,
                    },
                    Some(Ok(event)) = events.next() => server.permission_event(event).await,
                    Ok(()) = async { recording.as_mut().unwrap().changed().await }, if recording.is_some() => {
                        // Elapsed time changes every second. Reuse the trace and skin list.
                        server.publish_panel(None);
                    }
                    Ok(()) = async { watched.as_mut().unwrap().changed().await }, if watched.is_some() => {
                        server.publish_panel(None);
                    }
                    change = changes.recv() => match change {
                        Ok(crate::control::SessionEvent::State(state)) => {
                            if matches!(state, SessionState::Paused | SessionState::Terminated)
                                && server.cancel_active(None).await.is_err() {
                                tracing::error!("uplink_cancel_failed");
                            }
                            server.refresh_panel().await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => server.0.cancel.cancel(),
                        _ => {}
                    }
                }
            }
            server.shutdown().await;
            if let Some(worker) = worker
                && let Err(e) = worker.await
            {
                tracing::warn!(panic = e.is_panic(), "watcher_stopped");
            }
        })
    }

    async fn shutdown(&self) {
        // Revoke authority and release synthetic inputs before waiting for the encoder.
        if self.stop().await.is_err() {
            tracing::error!("host_shutdown_failed");
        }
        if let Some(recording) = &self.0.recording {
            recording.shutdown().await;
        }
    }

    async fn sync_recording_settings(&self) {
        let Some(recording) = &self.0.recording else {
            return;
        };
        let path = self.0.config.clone();
        if let Ok(Ok(app)) = tokio::task::spawn_blocking(move || AppConfig::from_file(path)).await {
            recording.update_settings(app.recording);
        }
    }

    async fn status(&self) -> Result<DaemonStatus, Failure> {
        self.sync_recording_settings().await;
        // A job releases its grant before unlocking the job slot.
        let job = self.0.job.lock().await;
        let (session, still_export) = self.control().client_status().await?;
        let grant_owner = session.grant_owner;
        Ok(DaemonStatus {
            prompt_report: true,
            session,
            still_export,
            grant_owner,
            settings: self.0.settings.borrow().clone(),
            active_route: self.0.active_route.clone(),
            active_jobs: usize::from(job.is_some()),
            permission_pending: job.as_ref().is_some_and(|j| j.pending.is_some()),
            instance: Some(self.instance().clone()),
            recording: self
                .0
                .recording
                .as_ref()
                .map_or_else(Default::default, RecordingController::status),
            watch: self.watch_status(),
            voice_device: self
                .0
                .voice_device
                .as_ref()
                .map_or_else(Default::default, |a| a.voice_device_state()),
        })
    }
    async fn refresh_panel(&self) {
        if let Ok(s) = self.status().await {
            let ledger = self.0.ledger.clone();
            let root = self.0.root.clone();
            let (last_trace, available_skins) = tokio::task::spawn_blocking(move || {
                let last = ledger.latest_spatial_trace(7).unwrap_or_else(|e| {
                    tracing::warn!(kind = ?e.kind(), "history_read_failed");
                    None
                });
                let skins = SkinCatalog::new(&root)
                    .and_then(|cat| cat.list_skins())
                    .unwrap_or_else(|e| {
                        tracing::warn!(kind = ?e.kind(), "skin_list_failed");
                        Vec::new()
                    });
                (last, skins)
            })
            .await
            .unwrap_or_else(|e| {
                tracing::error!(panic = e.is_panic(), "panel_refresh_aborted");
                Default::default()
            });
            self.publish_panel(Some(QuickPanel {
                active_route: s.active_route,
                active_jobs: s.active_jobs,
                permission_pending: s.permission_pending,
                session_state: Some(s.session.state),
                available_skins,
                last_trace,
                settings: s.settings,
                recording: s.recording,
                watch: s.watch,
                uplink_progress: None,
            }));
        }
    }

    fn publish_panel(&self, refreshed: Option<QuickPanel>) {
        let mut panel = self.0.panel.lock().unwrap();
        if let Some(refreshed) = refreshed {
            *panel = refreshed;
        }
        // A full refresh may have waited for disk I/O while live data changed.
        panel.uplink_progress = self.latest_progress();
        panel.watch = self.watch_status();
        if let Some(recording) = &self.0.recording {
            panel.recording = recording.status();
        }
        if self.0.tray.update(panel.clone()).is_err() {
            tracing::warn!("tray_update_failed");
        }
        self.0.overlay.set_quick_panel(panel.clone());
    }

    async fn stop(&self) -> Result<(), Failure> {
        let stopped = self.control().stop().await;
        self.cancel_active(None).await?;
        self.0.overlay.cancel_visual_replay();
        stopped.map_err(Into::into)
    }

    /// Origin is chosen by an in-process caller. Wire prompts are always CLI.
    pub async fn prompt(&self, owner: GrantOwner, text: String) -> IpcResponse {
        self.run_prompt(owner, text, false)
            .await
            .unwrap_or_else(Into::into)
    }
    async fn run_prompt(&self, owner: GrantOwner, text: String, with_report: bool) -> Response {
        let origin = match owner {
            GrantOwner::Cli => CommandOrigin::Cli,
            GrantOwner::Tui => CommandOrigin::Tui,
            GrantOwner::Voice if self.0.settings.borrow().muted => {
                return Err(Failure::Invalid("muted"));
            }
            GrantOwner::Voice => CommandOrigin::CommittedSpeech,
            _ => return Err(Failure::Invalid("invalid_origin")),
        };
        if text.trim().is_empty() {
            return Err(Failure::Invalid("empty_prompt"));
        }
        let control = self.control().clone();
        if !control.can_route_prompt(origin, &text) {
            return Err(Failure::Invalid("brain_disabled"));
        }
        let grant = self.acquire_grant(owner).await?;
        match control.status().await?.state {
            SessionState::Paused | SessionState::Terminated => {
                return Err(Failure::Invalid("blocked"));
            }
            SessionState::Running | SessionState::Reviewing | SessionState::Editing => {
                return Err(Failure::Invalid("session_busy"));
            }
            _ => {}
        }
        // Disconnecting a client must not release ownership of an executing turn.
        let report = tokio::spawn(async move {
            let _grant = grant;
            control.command_report(origin, text).await
        })
        .await
        .map_err(|_| Failure::Invalid("command_aborted"))??;
        let outcome = report.outcome;
        self.0.overlay.set_companion_outcome(outcome);
        Ok(if with_report {
            IpcResponse::PromptReport {
                outcome,
                failure: report.failure,
            }
        } else {
            IpcResponse::CommandOutcome(outcome)
        })
    }

    pub async fn request(&self, request: IpcRequest) -> IpcResponse {
        self.dispatch(request).await.unwrap_or_else(Into::into)
    }
    async fn dispatch(&self, request: IpcRequest) -> Response {
        use IpcRequest::*;
        let control = self.control();
        match request {
            ReadSessionEvents { after } => {
                use crate::session_events::SessionEventStream;
                let reader = self.control().session_events().await?;
                let events = tokio::task::spawn_blocking(move || reader.read_after(after))
                    .await
                    .map_err(|_| Failure::Invalid("unavailable"))?;
                return Ok(IpcResponse::SessionEvents(events));
            }
            Status | StatusCurrent => return Ok(IpcResponse::Status(self.status().await?)),
            External(wire) => {
                wire.validate(self.instance())?;
                let mut reply = self.0.host.request(wire.request).await?;
                if let crate::host::ExternalReply::Status(status) = &mut reply {
                    status.recording = self
                        .0
                        .recording
                        .as_ref()
                        .is_some_and(|r| r.status().is_active());
                }
                return Ok(IpcResponse::External(reply));
            }
            Prompt { text } => return self.run_prompt(GrantOwner::Cli, text, false).await,
            PromptWithReport { text, nonce } => {
                let instance = self.instance();
                if nonce != instance.nonce
                    || instance.protocol_version != crate::host::IPC_PROTOCOL_VERSION
                {
                    return Err(Failure::Invalid("protocol_mismatch"));
                }
                return self.run_prompt(GrantOwner::Cli, text, true).await;
            }
            Observe(request) => return Ok(self.0.host.observe(request, None).await?.into()),
            ObserveRoi { request, roi } => {
                return Ok(self.0.host.observe(request, Some(roi)).await?.into());
            }
            ObserveSince {
                request,
                roi,
                since,
            } => {
                return Ok(
                    match self.0.host.observe_since(request, roi, since).await? {
                        ObserveResult::Full(obs) => obs.into(),
                        ObserveResult::Unchanged {
                            observation_id,
                            bounds,
                            monitors,
                            active_window,
                            pointer,
                            digest,
                        } => IpcResponse::ObservationUnchanged {
                            observation_id,
                            bounds,
                            monitors,
                            active_window,
                            pointer,
                            digest,
                        },
                    },
                );
            }
            SubmitCapabilities => return Ok(IpcResponse::SubmitCapabilities { options: true }),
            SubmitWithOptions {
                envelope,
                update,
                owner,
                options,
            } => {
                if options == crate::host::SubmitOptions::default() {
                    return Err(Failure::Invalid("invalid_request"));
                }
                let reply = self
                    .0
                    .host
                    .submit_with_options(owner, envelope, update, options)
                    .await?;
                return Ok(IpcResponse::SubmittedWithOptions(reply));
            }
            Submit {
                envelope,
                update,
                owner,
            } => {
                let outcome = self.0.host.submit(owner, envelope, update).await?;
                return Ok(IpcResponse::Submitted(outcome));
            }
            Pause => {
                control.pause().await?;
                self.cancel_active(None).await?;
            }
            Resume => control.resume().await?,
            Stop => self.stop().await?,
            Shutdown => return Ok(IpcResponse::Accepted),
            ResetSession => {
                let job = self.0.job.lock().await;
                if job.as_ref().is_some_and(|j| j.pending.is_some()) {
                    return Ok(IpcResponse::Reset(
                        SessionResetOutcome::AgentPermissionActive,
                    ));
                }
                let outcome = control
                    .reset_session(SessionResetReason::UserRequested)
                    .await?;
                let active = job.as_ref().map(|j| j.id);
                drop(job);
                if matches!(outcome, SessionResetOutcome::Reset { .. })
                    && let Some(id) = active
                {
                    self.cancel_active(Some(id)).await?;
                }
                self.refresh_panel().await;
                return Ok(IpcResponse::Reset(outcome));
            }
            UpdateSettings(patch) => return self.update_settings(patch, false, false).await,
            ReplayHistory {
                session_id,
                timestamp_ms,
            } => {
                let ledger = self.0.ledger.clone();
                let steps = tokio::task::spawn_blocking(move || {
                    ledger.find_history_steps_at(session_id, timestamp_ms)
                })
                .await
                .map_err(|_| Failure::Invalid("history_unavailable"))??
                .ok_or(Failure::Invalid("history_not_found"))?;
                if !matches!(
                    control.status().await?.state,
                    SessionState::Ready | SessionState::Listening | SessionState::Paused
                ) {
                    return Err(Failure::Invalid("session_busy"));
                }
                self.0
                    .overlay
                    .start_visual_replay(steps)
                    .await
                    .map_err(|_| Failure::Invalid("replay_unavailable"))?;
            }
            MemoryRead { .. } | MemoryAppend { .. } | MemoryForget { .. } | MemoryReload => {
                return self.memory(request).await;
            }
            UplinkList => return Ok(IpcResponse::Uplinks(self.uplink_list().await)),
            UplinkPrompt { name, text } => return self.start_job(name, text).await,
            UplinkSteer { job_ref, text } => return self.steer(job_ref, text).await,
            UplinkProgress {
                job_ref,
                after_seq,
                limit,
            } => return self.progress(job_ref, after_seq, limit),
            UplinkCancel { job_ref } => self.cancel_active(Some(job_ref)).await?,
            RecordStart | RecordStop | RecordStatus => {
                if matches!(request, RecordStart | RecordStatus) {
                    self.sync_recording_settings().await;
                }
                let recording = self
                    .0
                    .recording
                    .as_ref()
                    .ok_or(Failure::Invalid("unavailable"))?;
                let status = match request {
                    RecordStart => recording.start().await,
                    RecordStop => recording.stop().await,
                    _ => Ok(recording.status()),
                };
                return Ok(status
                    .map(IpcResponse::Recording)
                    .unwrap_or_else(Into::into));
            }
        }
        self.refresh_panel().await;
        Ok(IpcResponse::Accepted)
    }

    async fn memory(&self, request: IpcRequest) -> Response {
        use IpcRequest::*;
        let profile = match &request {
            MemoryRead { profile }
            | MemoryAppend { profile, .. }
            | MemoryForget { profile, .. } => profile.as_ref(),
            _ => None,
        }
        .unwrap_or(&self.0.profile);
        let store = MemoryStore::new(&self.0.root, profile)?;
        let reload = !matches!(request, MemoryRead { .. });
        let explicit_reload = matches!(request, MemoryReload);
        let snapshot = tokio::task::spawn_blocking(move || match request {
            MemoryAppend { entry, .. } => store.append(&entry),
            MemoryForget {
                revision, index, ..
            } => store.forget(revision, index),
            MemoryRead { .. } | MemoryReload => store.load(),
            _ => unreachable!(),
        })
        .await
        .map_err(|_| Failure::Invalid("memory_unavailable"))??;
        if reload {
            if self.control().reload_memory().await.is_err() {
                return Err(Failure::Invalid(if explicit_reload {
                    "memory_reload_failed"
                } else {
                    "memory_saved_reload_failed"
                }));
            }
            self.refresh_panel().await;
        }
        Ok(IpcResponse::Memory {
            profile: snapshot.profile,
            revision: snapshot.revision,
            entries: snapshot.text.lines().map(String::from).collect(),
        })
    }
}

impl DaemonServer {
    pub async fn panel_action(&self, action: PanelAction) -> IpcResponse {
        use PanelAction::*;
        let mut patch = RuntimeSettingsPatch::default();
        match action {
            TogglePanel => {
                self.0.overlay.toggle_quick_panel();
                return IpcResponse::Accepted;
            }
            Pause => return self.request(IpcRequest::Pause).await,
            Resume => return self.request(IpcRequest::Resume).await,
            Stop => return self.request(IpcRequest::Stop).await,
            ResetSession => return self.request(IpcRequest::ResetSession).await,
            ReplayHistory {
                session_id,
                timestamp_ms,
            } => {
                return self
                    .request(IpcRequest::ReplayHistory {
                        session_id,
                        timestamp_ms: Some(timestamp_ms),
                    })
                    .await;
            }
            ShowAgentPermission => return self.show_permission().await.unwrap_or_else(Into::into),
            Quit => {
                self.0.cancel.cancel();
                return IpcResponse::Accepted;
            }
            OpenConsole => {
                let exe = std::env::current_exe().ok();
                let config_path = self.0.config.clone();
                let spawned = exe.is_some_and(|exe| spawn_console(&exe, &config_path));
                return if spawned {
                    IpcResponse::Accepted
                } else {
                    Failure::Invalid("console_unavailable").into()
                };
            }
            SetMode(v) => patch.mode = Some(v),
            SetPacing(v) => patch.pacing = Some(v),
            SelectSkin(v) => patch.skin = Some(v),
            SetLocale(v) => patch.locale = Some(v),
            SetHudStyle(v) => patch.hud_style = Some(v),
            SetHudAnchor(v) => patch.hud_anchor = Some(v),
            ToggleMute => {
                return self
                    .update_settings(patch, true, true)
                    .await
                    .unwrap_or_else(Into::into);
            }
            StartRecording => return self.request(IpcRequest::RecordStart).await,
            StopRecording => return self.request(IpcRequest::RecordStop).await,
        }
        self.update_settings(patch, true, false)
            .await
            .unwrap_or_else(Into::into)
    }

    async fn update_settings(
        &self,
        p: RuntimeSettingsPatch,
        local: bool,
        toggle: bool,
    ) -> Response {
        let mut claim = self.0.updates.lock().await;
        let old = self.0.settings.borrow().clone();
        let mut s = RuntimeSettings {
            revision: old.revision,
            mode: p.mode.unwrap_or(old.mode),
            pacing: p.pacing.unwrap_or(old.pacing),
            motion_trail: p.motion_trail.unwrap_or(old.motion_trail),
            skin: p.skin.unwrap_or_else(|| old.skin.clone()),
            locale: p.locale.unwrap_or(old.locale),
            hud_anchor: p.hud_anchor.unwrap_or(old.hud_anchor),
            hud_style: p.hud_style.unwrap_or(old.hud_style),
            muted: old.muted,
        };
        if !local && s.mode < old.mode {
            return Err(Failure::Invalid("local_mode_change_required"));
        }
        // Acquire before persisting or exposing a more permissive mode. A
        // failed settings write drops this provisional claim.
        let entering = if old.mode >= ExecutionMode::DryRun && s.mode < ExecutionMode::DryRun {
            Some(
                DesktopClaim::try_acquire(&self.0.root.join("run")).map_err(|e| match e {
                    crate::control::ClaimError::Busy(_) => Failure::Invalid("busy"),
                    crate::control::ClaimError::Io { source, .. } => source.into(),
                })?,
            )
        } else {
            None
        };
        let control = self.control();
        // A config writer may hold the file lock. Suspend incompatible work
        // before waiting on it, even if persistence ultimately fails.
        if s.mode.is_stricter_than(old.mode) {
            if matches!(
                control.status().await?.state,
                SessionState::Running | SessionState::Reviewing
            ) {
                control.pause().await?;
            }
            if matches!(s.mode, ExecutionMode::Guide | ExecutionMode::DryRun) {
                self.cancel_active(None).await?;
            }
        }
        s.muted = if toggle {
            !old.muted
        } else {
            p.muted.unwrap_or(old.muted)
        };
        if s == old {
            return Ok(IpcResponse::Settings(s));
        }
        let persisted_changed = s.mode != old.mode
            || s.pacing != old.pacing
            || s.motion_trail != old.motion_trail
            || s.skin != old.skin
            || s.locale != old.locale
            || s.hud_anchor != old.hud_anchor
            || s.hud_style != old.hud_style;
        if persisted_changed {
            let path = self.0.config.clone();
            let patch = RuntimeSettingsPatch {
                mode: (s.mode != old.mode).then_some(s.mode),
                pacing: (s.pacing != old.pacing).then_some(s.pacing),
                motion_trail: (s.motion_trail != old.motion_trail).then_some(s.motion_trail),
                skin: (s.skin != old.skin).then(|| s.skin.clone()),
                locale: (s.locale != old.locale).then_some(s.locale),
                hud_anchor: (s.hud_anchor != old.hud_anchor).then_some(s.hud_anchor),
                hud_style: (s.hud_style != old.hud_style).then_some(s.hud_style),
                muted: None,
            };
            tokio::task::spawn_blocking(move || save_runtime_settings_patch(&path, &patch))
                .await
                .map_err(|_| Failure::Invalid("settings_unavailable"))??;
        }
        if old.mode != s.mode {
            control.set_execution_mode(s.mode).await?;
            if s.mode >= ExecutionMode::DryRun || entering.is_some() {
                *claim = entering;
            }
        }
        if old.pacing != s.pacing {
            control.set_pacing(s.pacing).await?;
        }
        if old.motion_trail != s.motion_trail {
            control.set_motion_trail(s.motion_trail).await?;
        }
        if old.muted != s.muted {
            control.set_muted(s.muted).await?;
        }
        let overlay = &self.0.overlay;
        overlay.set_locale(s.locale);
        overlay.set_skin(s.skin.clone());
        overlay.set_hud_anchor(s.hud_anchor);
        overlay.set_hud_style(s.hud_style);
        s.revision += 1;
        self.0.settings.send_replace(s.clone());
        self.refresh_panel().await;
        Ok(IpcResponse::Settings(s))
    }
}

/// Terminal emulators tried in order when opening the console on Linux.
#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
const LINUX_TERMINAL_LAUNCHERS: &[(&str, &[&str])] = &[
    ("x-terminal-emulator", &["-e"]),
    ("kitty", &["-e"]),
    ("alacritty", &["-e"]),
    ("wezterm", &["start", "--"]),
    ("gnome-terminal", &["--"]),
    ("konsole", &["-e"]),
    ("ghostty", &["-e"]),
    ("xterm", &["-e"]),
];

fn spawn_console(exe: &std::path::Path, config_path: &std::path::Path) -> bool {
    use std::process::{Command, Stdio};
    let mut ui_args: Vec<std::ffi::OsString> = Vec::new();
    if config_path.exists() {
        ui_args.push("--config".into());
        ui_args.push(config_path.as_os_str().to_os_string());
    }
    ui_args.push("ui".into());
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(exe)
            .args(&ui_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .args(["-a", "Terminal"])
            .arg(exe)
            .arg("--args")
            .args(&ui_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        for (term, prefix) in LINUX_TERMINAL_LAUNCHERS {
            if Command::new(term)
                .args(*prefix)
                .arg(exe)
                .args(&ui_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_ok()
            {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{
        ExternalReply, ExternalRequest, HostError, IpcHost, RequestId, RequestState,
        local::test_host,
    };

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    #[test]
    fn open_console_supports_ghostty() {
        // Regression: on machines whose only installed terminal is Ghostty,
        // "Open console" failed with console_unavailable because the Linux
        // launcher list did not include it.
        let expected: &[&str] = &["-e"];
        assert!(
            LINUX_TERMINAL_LAUNCHERS
                .iter()
                .any(|entry| entry.0 == "ghostty" && entry.1 == expected),
            "Open console must try ghostty on Linux"
        );
    }

    #[tokio::test]
    async fn external_v2_fences_the_nonce_before_routing_and_keeps_the_registration() {
        let (local, desktop) = test_host().await;
        let dir = tempfile::tempdir().unwrap();
        let server = DaemonServer::new(
            local.control().clone(),
            Arc::new(crate::overlay::FakeOverlay::new()),
            dir.path().join("app.toml"),
            &AppConfig::default(),
            JsonlLedger::new(dir.path().join("logs")).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("run/test.sock");
        #[cfg(windows)]
        let endpoint = PathBuf::from(format!(r"\\.\pipe\deskdive-{}", Uuid::new_v4()));
        let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
        let ipc = Arc::new(LocalIpcClient::new(endpoint));
        let host = IpcHost::new(ipc.clone());
        let ext = host.external().unwrap();
        let ExternalReply::Registered(caps) =
            ext.request(ExternalRequest::RegisterClient).await.unwrap()
        else {
            panic!()
        };
        let client = caps.client_scope;
        let request_id = RequestId(1);
        let begin = ExternalRequest::BeginTurn { client, request_id };
        let stale = IpcRequest::External(ExternalIpcRequest {
            nonce: Uuid::new_v4(),
            request: begin.clone(),
        });
        assert!(
            matches!(ipc.request(stale).await.unwrap(), IpcResponse::Error {code, ..} if code == "protocol_mismatch")
        );
        assert_eq!(local.status().await.unwrap().state, SessionState::Ready);
        let reply = ext.request(begin).await.unwrap();
        assert!(matches!(
            &reply,
            ExternalReply::Result(RequestState::Begun(_))
        ));
        assert_eq!(
            ext.request(ExternalRequest::GetResult { client, request_id })
                .await
                .unwrap(),
            reply
        );

        let observe = |include_image, since_observation_id| ExternalRequest::Observe {
            client,
            include_image,
            since_observation_id,
            monitor_id: None,
            roi: None,
            max_size: None,
        };
        assert!(matches!(
            ext.request(observe(false, Some(1))).await,
            Err(HostError::Invalid(_))
        ));
        if !caps.operations.semantic_only {
            assert!(matches!(
                ext.request(observe(false, None)).await,
                Err(HostError::Unavailable(_))
            ));
        }
        assert!(desktop.observations().is_empty());
        let ExternalReply::Image {
            viewport,
            result: ObserveResult::Full(_),
        } = ext.request(observe(true, None)).await.unwrap()
        else {
            panic!()
        };
        let next = ext
            .request(observe(true, Some(viewport.source.observation_id.get())))
            .await
            .unwrap();
        let ExternalReply::Image {
            result: ObserveResult::Unchanged { .. },
            viewport,
        } = next
        else {
            panic!()
        };
        assert_eq!(server.host().jpeg_encodes(), 1);
        // A separate short-lived request must reach the Owner while the
        // first connection is still awaiting the held step's settlement.
        let hold = ExternalRequest::Act {
            client,
            request_id: RequestId(2),
            action: crate::host::ActRequest {
                observation: viewport.source,
                coordinates: Default::default(),
                options: Default::default(),
                action: crate::host::ExternalAction::Hold(crate::control::HoldSpec {
                    duration_ms: 1000.try_into().unwrap(),
                    inputs: crate::control::HeldGroup::Keys {
                        keys: crate::control::HeldKeys::One(["a".into()]),
                        modifier: None,
                    },
                }),
            },
        };
        let release = async {
            while desktop.held_keys().is_empty() {
                tokio::task::yield_now().await;
            }
            let ExternalReply::Result(RequestState::InFlight(step)) = ext
                .request(ExternalRequest::GetResult {
                    client,
                    request_id: RequestId(2),
                })
                .await
                .unwrap()
            else {
                panic!()
            };
            ext.request(ExternalRequest::Release {
                client,
                request_id: RequestId(3),
                step,
            })
            .await
            .unwrap()
        };
        let (held, released) = tokio::time::timeout(std::time::Duration::from_millis(750), async {
            tokio::join!(ext.request(hold), release)
        })
        .await
        .unwrap();
        assert_eq!(released, ExternalReply::Result(RequestState::Completed));
        assert!(matches!(
            held.unwrap(),
            ExternalReply::Result(RequestState::Submitted(_))
        ));
        assert!(desktop.held_keys().is_empty());
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
    }
}
