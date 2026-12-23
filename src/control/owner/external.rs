//! Owner-side coordination. The registration survives the request connection.
use super::*;
use crate::{
    desktop::{
        CoordinateSpace, ObservationRef, ObservationViewport, ViewId,
        index::{Freshness, ProposalEvidence},
        viewport::ViewContext,
    },
    host::{
        ActRequest, CanonicalMutation, ClientId, CompanionSignal, ExternalAction, ExternalHost,
        ExternalRegistry, ExternalReply, ExternalRequest, ExternalRoute, ExternalTurnState, Host,
        HostCapabilities, HostError, HostOperations, LocalHost, ObserveResult, RequestId,
        RequestState, ReviewId, SubmissionOutcome, SubmitReply, SurfaceCapabilities,
    },
    models::{FrameDelivery, FrameRecipient, FrameView},
    session_events::SessionEventStream,
    surface::{
        ConnectionBinding, ConnectionScope, GestureSet, LocalConnection,
        external::AdapterMessage,
        frame::{FrameFormat, FrameSequence},
        tap::{FrameTapState, keeps_indicator_visible},
    },
};
use ExternalTurnState::{Executing, Reviewing as InReview, Working};
use RefusalCode::{InputUnavailable, StaleContext};

pub(in crate::control) type Response = oneshot::Sender<Result<ExternalReply, HostError>>;
pub(super) struct Mutation {
    pub client: ClientId,
    pub id: RequestId,
    pub hold: Option<HoldSpec>,
    pub refusal: Option<RefusalCode>,
    reply: Option<Response>,
}

pub(super) struct Remote {
    pub policy_reason: Option<PolicyRestriction>,
    pub tap: FrameTapState,
    pub connections: Vec<LocalConnection>,
    pub registry: ExternalRegistry,
    pub inflight: Option<Mutation>,
    pub view: Option<(ObservationViewport, FrameDelivery)>,
    pub hint: Option<(ClientId, Instant, crate::host::PointerHint)>,
    pub edit_destination: crate::host::CommandDestination,
    pub semantic: Option<Arc<work::SemanticBinding>>,
    pub companion: Option<ClientId>,
    pub gate: crate::models::VoiceGateHint,
    last_signal: std::collections::HashMap<ClientId, u64>,
    last_report: Option<u64>,
}

impl Remote {
    pub fn new(
        session: &str,
        instance_id: Uuid,
        config: &ControlConfig,
        desktop: &dyn DesktopBackend,
        overlay: &dyn Overlay,
    ) -> Self {
        let capabilities = Self::capabilities(instance_id, config, desktop, overlay);
        let registry = ExternalRegistry::new(session.into(), capabilities);

        Self {
            policy_reason: None,
            tap: if config.frame_tap.enabled {
                FrameTapState::Available
            } else {
                FrameTapState::Disabled
            },
            connections: Vec::new(),
            registry,
            inflight: None,
            view: None,
            hint: None,
            edit_destination: crate::host::CommandDestination::LocalBrain,
            semantic: None,
            companion: None,
            gate: Default::default(),
            last_signal: Default::default(),
            last_report: None,
        }
    }

    fn capabilities(
        instance_id: Uuid,
        config: &ControlConfig,
        desktop: &dyn DesktopBackend,
        overlay: &dyn Overlay,
    ) -> HostCapabilities {
        let caps = desktop.capabilities();
        let visible = overlay.is_visible_surface();
        let live = !desktop.external().is_some_and(|(s, _)| s.revoked());
        let native = desktop.binding().kind == SurfaceKind::Native;
        let intervention = (caps.physical_input_monitoring && caps.intervention.is_some())
            || desktop.external_intervention();
        let act = live && caps.input_injection && intervention;
        let hold = act && desktop.supports_hold();
        let mut surface = desktop
            .external()
            .map(|(s, _)| s.capabilities().clone())
            .unwrap_or(SurfaceCapabilities {
                kind: SurfaceKind::Native,
                binding_generation: desktop.binding().reference.binding_generation,
                gestures: GestureSet {
                    r#move: act,
                    click: act,
                    drag: act,
                    scroll: act,
                    key: act,
                    hold,
                    text: act,
                },
                max_hold_ms: config.max_hold_ms,
                frame_formats: vec![FrameFormat::Jpeg],
                regions: vec![],
            });
        surface.max_hold_ms = surface.max_hold_ms.min(config.max_hold_ms);
        if !act {
            surface.gestures = GestureSet::default();
        }
        HostCapabilities {
            instance_id,
            operations: HostOperations {
                observe: live && caps.capture,
                annotate: true,
                act,
                release: act,
                get_result: true,
                external_turn: true,
                take_command: visible,
                companion: config.companion.enabled,
                read_session_events: config.session_events.enabled,
                ..Default::default()
            },
            intervention: live && intervention,
            confirmation: visible && intervention && live && overlay.supports_confirmation(),
            preflight: act,
            client_scope: ClientId(Uuid::nil()),
            action_admission: act && config.execution_mode <= ExecutionMode::StepConfirm,
            text_entry: act
                && (native
                    || config
                        .surface
                        .external
                        .as_ref()
                        .is_some_and(|s| s.allow_text)),
            surface,
        }
    }

    pub fn active(&self) -> bool {
        self.registry.turn().is_some_and(|t| t.active())
    }

    pub fn transition(&mut self, to: ExternalTurnState) {
        if let Some(t) = self.registry.turn().filter(|t| t.active() && t.state != to) {
            let _ = self
                .registry
                .transition(t.client, t.id, t.state, to, Instant::now());
        }
    }
}

impl ExternalHost for ControlHandle {
    fn request(&self, request: ExternalRequest) -> BoxFuture<'_, Result<ExternalReply, HostError>> {
        Box::pin(async move {
            if matches!(request, ExternalRequest::ReleaseAll) {
                self.release_all().await?;
                return Ok(ExternalReply::Acknowledged);
            }
            let capture = match &request {
                ExternalRequest::Observe {
                    client,
                    include_image: true,
                    monitor_id,
                    roi: None,
                    max_size,
                    ..
                } => Some((
                    *client,
                    CaptureRequest {
                        monitor_id: monitor_id.clone(),
                        max_size: *max_size,
                    },
                )),
                _ => None,
            };
            let (tx, rx) = oneshot::channel();
            self.controls
                .send(Control::External(Box::new(request), tx))
                .await
                .map_err(|_| ControlError::Unavailable)?;
            let reply = rx.await.map_err(|_| ControlError::Unavailable)??;
            if let Some((client, request)) = capture
                && matches!(reply, ExternalReply::Acknowledged)
            {
                let image = LocalHost::new(self.clone()).observe(request, None).await?;
                let viewport = self
                    .delivered_view(client, image.observation_id, None)
                    .await?;
                return Ok(ExternalReply::Image {
                    result: ObserveResult::Full(image),
                    viewport,
                });
            }
            Ok(reply)
        })
    }
}

impl ControlHandle {
    /// A read-only check for a registered client. Does not capture, allocate
    /// an image ID or advance the recipient's baseline.
    pub async fn observation_access(
        &self,
        client: ClientId,
    ) -> Result<crate::host::ObservationAccess, ControlError> {
        ask(&self.controls, |reply| {
            Control::ObservationAccess(client, reply)
        })
        .await
    }

    pub(crate) async fn delivered_view(
        &self,
        client: ClientId,
        id: u64,
        view: Option<crate::host::DeliveredView>,
    ) -> Result<ObservationViewport, ControlError> {
        ask(&self.controls, |reply| {
            Control::Delivered(client, id, view, reply)
        })
        .await
    }

    pub(crate) async fn publish_semantic(
        &self,
        source: crate::host::observation::SemanticSource,
        sample: crate::desktop::SemanticSnapshot,
    ) -> Result<(), ControlError> {
        ask(&self.controls, |reply| {
            Control::Semantic(Box::new(source), Box::new(sample), reply)
        })
        .await
    }

    /// Only the bound adapter transport supplies these messages.
    pub async fn adapter_message(&self, message: AdapterMessage) -> Result<(), ControlError> {
        ask(&self.controls, |reply| {
            Control::Adapter(Box::new(message), reply)
        })
        .await
    }

    pub async fn release_all(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::ReleaseAll).await
    }
}

impl Owner {
    pub(super) fn refresh_capabilities(&mut self) {
        let caps = Remote::capabilities(
            self.index.instance_id,
            &self.config,
            self.desktop.as_ref(),
            self.overlay.as_ref(),
        );
        self.remote.registry.set_capabilities(caps);
    }

    pub(super) fn supervision(&self) -> SupervisionStatus {
        let visible = self.overlay.is_visible_surface();
        SupervisionStatus {
            surface: self.binding.kind,
            external_working: self
                .remote
                .registry
                .turn()
                .is_some_and(|t| t.state == Working),
            hold: if !self.held.clear() {
                HoldState::ReleasePending
            } else {
                self.hold_state()
            },
            hud_visible: visible,
            confirmation_available: visible
                && self.overlay.supports_confirmation()
                && self.intervention_available(),
            frame_tap: if visible
                && self.desktop.capabilities().capture_exclusion
                && self
                    .overlay
                    .hud_diagnostics()
                    .is_some_and(keeps_indicator_visible)
            {
                self.remote.tap
            } else {
                FrameTapState::Disabled
            },
            companion: self.config.companion.clone(),
            companion_connected: self.remote.companion.is_some(),
            speech_gate: self
                .config
                .companion
                .voice_gate
                .then(|| self.remote.gate.state(Instant::now())),
            policy_reason: self.remote.policy_reason,
        }
    }

    pub(super) fn connect_local(
        &mut self,
        scope: ConnectionScope,
    ) -> Result<LocalConnection, ControlError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if blocked(self.status.state)
            || self.pending.is_some()
            || scope == ConnectionScope::Adapter
            || (scope == ConnectionScope::FrameTap
                && (!self.config.frame_tap.enabled
                    || !self.overlay.is_visible_surface()
                    || !self.desktop.capabilities().capture_exclusion
                    // The first capture can establish the strategy. Sharing requires positive evidence.
                    || self.overlay.hud_diagnostics().is_some_and(|hud| !keeps_indicator_visible(hud))
                    || self
                        .remote
                        .connections
                        .iter()
                        .any(|c| c.binding().scope == scope)))
        {
            return Err(ControlError::Unavailable);
        }
        let registration_id = if scope == ConnectionScope::Controller {
            self.refresh_capabilities();
            self.remote
                .registry
                .register_client(Instant::now())
                .client_scope
        } else {
            ClientId(Uuid::new_v4())
        };
        let connection = LocalConnection::new(ConnectionBinding {
            instance_id: self.index.instance_id,
            session_id: self.status.session_id.clone(),
            registration_id,
            surface: self.binding.reference,
            connection_id: NEXT.fetch_add(1, Ordering::Relaxed),
            scope,
        });
        self.remote.connections.push(connection.clone());
        Ok(connection)
    }

    pub(super) fn forget_client(&mut self, client: ClientId) {
        self.remote.semantic.take_if(|s| s.source.client == client);
        self.remote
            .view
            .take_if(|(_, delivery)| delivery.recipient == FrameRecipient::Client(client));
        self.remote.last_signal.remove(&client);
        if self.remote.companion == Some(client) {
            self.close_voice_gate();
            self.remote.companion = None;
        }
    }

    pub(super) fn disconnect_local(&mut self, id: u64) {
        if let Some(index) = self
            .remote
            .connections
            .iter()
            .position(|c| c.binding().connection_id == id)
        {
            let connection = self.remote.connections.swap_remove(index);
            connection.revoke();
            if connection.binding().scope == ConnectionScope::FrameTap {
                self.remote.tap = FrameTapState::Revoked;
            } else {
                let client = connection.binding().registration_id;
                self.forget_client(client);
                self.remote.registry.retire_client(client);
            }
        }
    }

    pub(super) fn revoke_connections(&mut self, tap_only: bool) {
        self.revoke_except(tap_only, None);
    }

    pub(super) fn revoke_except(&mut self, tap_only: bool, keep: Option<ClientId>) {
        while let Some(id) = self
            .remote
            .connections
            .iter()
            .find(|c| {
                Some(c.binding().registration_id) != keep
                    && (!tap_only || c.binding().scope == ConnectionScope::FrameTap)
            })
            .map(|c| c.binding().connection_id)
        {
            self.disconnect_local(id);
        }
    }

    pub(super) fn hold_state(&self) -> HoldState {
        self.holding
            .as_ref()
            .map_or(HoldState::Free, |a| *a.phase.lock().unwrap())
    }

    pub(super) fn release_hold(&self) {
        if let Some(a) = self
            .holding
            .as_ref()
            .or(self.attempt.as_ref())
            .filter(|a| a.hold.is_some())
        {
            a.release.cancel();
        }
    }

    pub(super) async fn priority_release(&mut self) -> Result<(), ControlError> {
        self.release_hold();
        if self.holding.is_some() {
            return Ok(());
        }
        let released = hold::release(&self.desktop).await;
        self.released(released.is_ok());
        Ok(released?)
    }

    pub(super) fn observation_access(
        &mut self,
        client: ClientId,
    ) -> Result<crate::host::ObservationAccess, ControlError> {
        if blocked(self.status.state) {
            return Err(ControlError::Blocked(self.status.state));
        }
        self.remote
            .registry
            .authorize_read(client, Instant::now())
            .map_err(|_| ControlError::Unavailable)?;
        Ok(crate::host::ObservationAccess {
            session_id: self.status.session_id.clone(),
            binding: self.binding,
            clock_origin: self.started,
            generation_id: self.status.generation_id,
            topology_revision: self.topology,
            excluded_apps: self.config.privacy.excluded_apps.clone(),
        })
    }

    pub(super) fn delivered(
        &mut self,
        client: ClientId,
        id: u64,
        delivered: Option<crate::host::DeliveredView>,
    ) -> Result<ObservationViewport, ControlError> {
        let err = || ControlError::InvalidRequest("stale_context".into());
        self.remote
            .registry
            .authorize_read(client, Instant::now())
            .map_err(|_| err())?;
        let source = self.reference(id).ok_or_else(err)?;
        if self.client_id() != Some(id) || blocked(self.status.state) {
            return Err(err());
        }
        let stamp = self.index.lookup(self.scope(), source).map_err(|_| err())?;
        let regions = self
            .desktop
            .external()
            .map(|(s, _)| s.capabilities().regions.clone())
            .unwrap_or_default();
        let delivered = delivered.unwrap_or(crate::host::DeliveredView {
            view_id: ViewId(id),
            roi: stamp.bounds,
            raster: self
                .client_observation
                .as_ref()
                .filter(|f| f.observation_id == id)
                .map_or(stamp.raster, |f| f.frame.dimensions()),
        });
        let view = ObservationViewport::new(
            delivered.view_id,
            stamp,
            delivered.roi,
            delivered.raster,
            regions,
        )?;
        let delivery = FrameDelivery {
            source,
            recipient: FrameRecipient::Client(client),
            view: FrameView::Clean,
            frame: FrameSequence {
                stream_generation: self.status.generation_id,
                sequence: id,
            },
            acknowledged_baseline: None,
        };
        self.remote.view = Some((view.clone(), delivery));
        self.emit(SessionFact::ViewDelivered {
            view_id: view.view_id,
            delivery,
        });
        Ok(view)
    }

    pub(super) fn publish_semantic(
        &mut self,
        source: crate::host::observation::SemanticSource,
        sample: crate::desktop::SemanticSnapshot,
    ) -> Result<(), ControlError> {
        if self.observation_access(source.client)? != source.access
            || self
                .remote
                .semantic
                .as_ref()
                .is_some_and(|old| old.sample.sampled_mono_us > sample.sampled_mono_us)
        {
            return Err(ControlError::InvalidRequest("stale_context".into()));
        }
        // A semantic-only read never captures pixels or changes the delivered view.
        let frame = self.client_observation.as_ref().or(self.last.as_ref());
        let geometry = frame
            .filter(|f| self.desktop.window_identity(f).as_ref() == Some(&sample.window))
            .and_then(|f| execution::window_geometry(self.desktop.as_ref(), f));
        self.remote.semantic = Some(Arc::new(work::SemanticBinding {
            source,
            sample,
            geometry,
            monitors: self.monitors.clone(),
        }));
        Ok(())
    }

    fn client_view(
        &self,
        client: ClientId,
        observation: ObservationRef,
    ) -> Result<ViewContext<'_>, RefusalCode> {
        let (view, delivery) = self.remote.view.as_ref().ok_or(StaleContext)?;
        let recipient = FrameRecipient::Client(client);
        let stream_generation = self.status.generation_id;
        let freshness = if self.binding.kind == SurfaceKind::Native {
            Freshness::Desktop
        } else {
            Freshness::External {
                instance_start: self.started,
                now_mono_us: self.started.elapsed().as_micros() as u64,
                frame_period_us: 1_000_000 / u64::from(crate::surface::frame::DEFAULT_FPS),
                max_age_us: None,
            }
        };
        let source = self.index.eligible(
            self.scope(),
            &ProposalEvidence {
                observation,
                retained: self.client_id().and_then(|id| self.reference(id)),
                scene_revision: self.status.scene_revision,
                recipient,
                stream_generation,
                delivery: Some(*delivery),
                region: None,
                target_region: None,
            },
            freshness,
        )?;
        Ok(ViewContext {
            source,
            regions: &view.regions,
            recipient,
            stream_generation,
            delivered: Some((view, *delivery)),
        })
    }

    fn resolve_act(
        &self,
        client: ClientId,
        req: ActRequest,
    ) -> Result<(Update, Option<HoldSpec>), RefusalCode> {
        let ctx = self.client_view(client, req.observation)?;
        let mut region = None;
        let mut point = |p: &mut NormPoint| -> Result<(), RefusalCode> {
            let resolved = req.coordinates.resolve(*p, &ctx, region)?;
            region = resolved.region;
            if req.coordinates != CoordinateSpace::SourceNormalized {
                *p = NormPoint::from_pixel(ctx.source.bounds, resolved.anchor.0, resolved.anchor.1)
                    .map_err(|_| StaleContext)?;
            }
            Ok(())
        };
        match req.action {
            ExternalAction::Update(mut u) => {
                if !effect(&u).is_actuation()
                    || req.options.validate(Some(GrantOwner::Mcp), &u).is_err()
                {
                    return Err(InputUnavailable);
                }
                match &mut u {
                    Update::Ready(
                        Action::Move {
                            target: Target::Point(p),
                        }
                        | Action::Click {
                            target: Target::Point(p),
                            ..
                        }
                        | Action::Scroll {
                            target: Target::Point(p),
                            ..
                        },
                    ) => point(p)?,
                    Update::Ready(Action::Drag {
                        from: Target::Point(p),
                        to: Target::Point(q),
                    }) => {
                        point(p)?;
                        point(q)?;
                    }
                    Update::Ready(Action::Key { .. } | Action::Text(_)) => {}
                    _ if self.binding.kind != SurfaceKind::Native
                        || req.coordinates != CoordinateSpace::SourceNormalized =>
                    {
                        return Err(InputUnavailable);
                    }
                    _ => {}
                }
                Ok((u, None))
            }
            ExternalAction::Hold(mut spec) => {
                if !self.remote.active()
                    || !crate::surface::external::valid_hold(&spec.inputs)
                    || req.options != SubmitOptions::default()
                {
                    return Err(InputUnavailable);
                }
                if let HeldGroup::Button { anchor, .. } = &mut spec.inputs {
                    point(anchor)?;
                }
                Ok((spec.safety_update(), Some(spec)))
            }
        }
    }

    pub(super) fn close_voice_gate(&mut self) {
        self.remote.gate = Default::default();
        self.models.speech.voice_gate_hint(self.remote.gate);
    }

    pub(super) async fn external_request(&mut self, request: ExternalRequest, reply: Response) {
        if matches!(
            request,
            ExternalRequest::RegisterClient | ExternalRequest::TakeCommand { .. }
        ) {
            self.refresh_capabilities();
        }
        if let ExternalRequest::RetireClient { client } = &request {
            self.forget_client(*client);
            for connection in &self.remote.connections {
                if connection.binding().registration_id == *client {
                    connection.revoke();
                }
            }
            if self.remote.hint.as_ref().is_some_and(|(c, ..)| c == client) {
                self.retire_pointing();
                let _ = self.paint_pointing().await;
            }
            if self
                .remote
                .registry
                .turn()
                .is_some_and(|t| t.active() && t.client == *client)
                || self
                    .remote
                    .inflight
                    .as_ref()
                    .is_some_and(|m| m.client == *client)
            {
                let _ = self.pause_for(PauseCause::ExternalInput).await;
            }
        }
        let now = Instant::now();
        let route = match self.remote.registry.prepare(request, now) {
            Ok(route) => route,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let (client, id, mutation) = match route {
            ExternalRoute::Reply(r) => {
                let _ = reply.send(Ok(r));
                return;
            }
            ExternalRoute::Reserved {
                client,
                request_id,
                mutation,
                ..
            } => (client, request_id, mutation),
            ExternalRoute::Forward(ExternalRequest::Observe { roi: None, .. }) => {
                let _ = reply.send(Ok(ExternalReply::Acknowledged));
                return;
            }
            ExternalRoute::Forward(ExternalRequest::ReadSessionEvents { after, .. }) => {
                let reader = self.stream.reader();
                tokio::task::spawn_blocking(move || {
                    let _ = reply.send(Ok(ExternalReply::Events(reader.read_after(after))));
                });
                return;
            }
            ExternalRoute::Forward(ExternalRequest::Companion {
                client,
                sequence,
                signal,
            }) => {
                let last = self.remote.last_signal.entry(client).or_default();
                let result = if sequence <= *last {
                    Err(HostError::Invalid("stale_context".into()))
                } else {
                    *last = sequence;
                    if self.remote.companion.replace(client) != Some(client) {
                        self.close_voice_gate();
                    }
                    match signal {
                        CompanionSignal::RequestStatus => {
                            Ok(ExternalReply::Status(crate::host::SecondaryStatus {
                                state: self.status.state,
                                pause_cause: self.status.pause_cause,
                                error_pause: self.status.error_pause,
                                active: self.turn.is_some(),
                                recording: false,
                                microphone_active: self.speech.is_some(),
                                pending_review: self.pending.is_some(),
                            }))
                        }
                        CompanionSignal::SubmitPrompt { text }
                            if self.config.companion.allow_prompts =>
                        {
                            let (tx, rx) = oneshot::channel();
                            self.command(
                                CommandOrigin::Companion,
                                text,
                                Some(CommandReply::Accepted(tx)),
                            )
                            .await;
                            tokio::spawn(async move {
                                let result = rx
                                    .await
                                    .unwrap_or(Err(ControlError::Unavailable))
                                    .map(|_| ExternalReply::Acknowledged)
                                    .map_err(Into::into);
                                let _ = reply.send(result);
                            });
                            return;
                        }
                        CompanionSignal::VoiceGateHint { open }
                            if self.config.companion.voice_gate && !blocked(self.status.state) =>
                        {
                            let hint = crate::models::VoiceGateHint::received(open, now);
                            if self.models.speech.voice_gate_hint(hint) {
                                self.remote.gate = hint;
                                Ok(ExternalReply::Acknowledged)
                            } else {
                                Err(HostError::Unavailable("voice_gate_unavailable".into()))
                            }
                        }
                        CompanionSignal::PointerHint(hint)
                            if self.config.companion.allow_pointer_hint =>
                        {
                            self.pointer_hint(client, hint)
                                .await
                                .map(|()| ExternalReply::Acknowledged)
                                .map_err(Into::into)
                        }
                        CompanionSignal::Pause => {
                            self.intervention = Some(InterventionOrigin::Companion);
                            self.pause_for(PauseCause::Operator)
                                .await
                                .map(|()| ExternalReply::Acknowledged)
                                .map_err(Into::into)
                        }
                        CompanionSignal::Stop => self
                            .interrupt(Terminated)
                            .await
                            .map(|()| ExternalReply::Acknowledged)
                            .map_err(Into::into),
                        _ => Err(HostError::Unavailable(
                            "companion operation unavailable".into(),
                        )),
                    }
                };
                let _ = reply.send(result);
                return;
            }
            _ => {
                let _ = reply.send(Err(HostError::Unavailable(
                    "external operation unavailable".into(),
                )));
                return;
            }
        };
        use CanonicalMutation::*;
        // Only a newly reserved conflicting Hold can retire an active one.
        if matches!(&mutation, Act(req) if matches!(req.action,ExternalAction::Hold(_)))
            && self
                .remote
                .inflight
                .as_ref()
                .is_some_and(|m| m.client == client && m.hold.is_some() && m.id != id)
        {
            self.release_hold();
        }
        let busy = self.job.is_some()
            || self.pending.is_some()
            || self.remote.inflight.is_some()
            || self.browser_check.is_some()
            || blocked(self.status.state)
            || !self.authority.is_active();
        let state = match mutation {
            Act(ActRequest {
                action: ExternalAction::Hold(spec),
                ..
            }) if spec.duration_ms.get() > self.remote.registry.max_hold_ms() => {
                RequestState::Refused(InputUnavailable)
            }
            Release(step) => {
                if self
                    .holding
                    .as_ref()
                    .or(self.attempt.as_ref())
                    .is_some_and(|a| a.hold.is_some() && a.step == step)
                {
                    self.release_hold();
                    RequestState::Completed
                } else {
                    RequestState::Refused(StaleContext)
                }
            }
            Finish { .. } => {
                let state =
                    self.remote
                        .registry
                        .finish(client, id, self.hold_state(), &self.held, now);
                if state == RequestState::Completed {
                    self.settle_turn().await;
                }
                state
            }
            _ if busy || !self.held.clear() || self.holding.is_some() => {
                RequestState::Refused(InputUnavailable)
            }
            BeginTurn if self.turn.is_none() => {
                self.begin_turn();
                let origin = self.proposal_origin();
                let state = self
                    .remote
                    .registry
                    .begin_turn(client, id, now, || Ok(origin));
                self.status.state = Running;
                let _ = self.present().await;
                state
            }
            Act(_) | Annotate(_) if self.turn.is_none() || self.remote.active() => {
                let (observation, options, action) = match mutation {
                    Act(req) => (req.observation, req.options, self.resolve_act(client, req)),
                    Annotate(a) => (
                        a.observation,
                        SubmitOptions::default(),
                        self.client_view(client, a.observation).and_then(|_| {
                            if a.coordinates != CoordinateSpace::SourceNormalized {
                                return Err(StaleContext);
                            }
                            Ok((
                                Update::SceneDelta {
                                    base_revision: self.status.scene_revision,
                                    changes: a.changes,
                                },
                                None,
                            ))
                        }),
                    ),
                    _ => unreachable!(),
                };
                let admitted = action.and_then(|(update, hold)| {
                    let grant = if effect(&update).requires_execution_authority()
                        && self.config.execution_mode <= ExecutionMode::StepConfirm
                    {
                        Some(
                            self.authority
                                .acquire(GrantOwner::Mcp, None, now.into())
                                .map_err(|_| InputUnavailable)?,
                        )
                    } else {
                        None
                    };
                    Ok((update, hold, grant))
                });
                match admitted {
                    Err(code) => RequestState::Refused(code),
                    Ok((update, hold, grant)) => {
                        self.remote.inflight = Some(Mutation {
                            client,
                            id,
                            hold,
                            refusal: None,
                            reply: Some(reply),
                        });
                        if grant.is_some() {
                            self.remote.transition(Executing);
                        }
                        let destination = Destination {
                            external: true,
                            grant,
                            options,
                            ..Destination::new(self.proposal_origin())
                        };
                        let envelope = Envelope {
                            session_id: self.status.session_id.clone(),
                            generation_id: self.status.generation_id,
                            seq: self.status.next_seq,
                            scene_revision: self.status.scene_revision,
                            observation_id: Some(observation.observation_id.get()),
                            command_id: id.0.to_string(),
                        };
                        self.submit(envelope, update, destination).await;
                        return;
                    }
                }
            }
            _ => RequestState::Refused(InputUnavailable),
        };
        self.remote.registry.settle(client, id, state.clone());
        let _ = reply.send(Ok(ExternalReply::Result(state)));
    }

    pub(super) fn external_result(
        &mut self,
        result: Result<ResultMsg, ControlError>,
        observation: Option<crate::host::HostObservation>,
    ) {
        let Some(mut m) = self.remote.inflight.take() else {
            return;
        };
        let reviewing = self.pending.is_some();
        let state = match (m.refusal, result) {
            (Some(RefusalCode::ConfirmationUnavailable), Ok(ResultMsg::Block(outcome))) => {
                RequestState::Submitted(Box::new(SubmitReply {
                    outcome: SubmissionOutcome::Block(outcome),
                    observation: None,
                }))
            }
            (Some(code), _) => RequestState::Refused(code),
            (_, Ok(msg)) => RequestState::Submitted(Box::new(SubmitReply {
                outcome: SubmissionOutcome::from_result(
                    msg,
                    self.status.review_id,
                    self.status.state,
                ),
                observation: observation
                    .filter(|frame| self.delivered(m.client, frame.observation_id, None).is_ok()),
            })),
            (_, Err(_)) => RequestState::Refused(InputUnavailable),
        };
        self.remote.registry.settle(m.client, m.id, state.clone());
        if let Some(tx) = m.reply.take() {
            let _ = tx.send(Ok(ExternalReply::Result(state)));
        }
        if reviewing {
            self.remote
                .transition(InReview(ReviewId(self.status.review_id.unwrap())));
            self.remote.inflight = Some(m);
        } else {
            self.remote.transition(Working);
        }
    }

    pub(super) async fn adapter(&mut self, message: AdapterMessage) -> Result<(), ControlError> {
        let invalid = || ControlError::InvalidRequest("stale_context".into());
        let (surface, actuator) = self.desktop.external().ok_or_else(invalid)?;
        match message {
            AdapterMessage::ExternalOperator { binding, report_id } => {
                let origin = surface
                    .operator(binding, report_id)
                    .map_err(|_| invalid())?;
                if self.remote.last_report.is_some_and(|id| report_id <= id) {
                    return Err(invalid());
                }
                self.remote.last_report = Some(report_id);
                if !matches!(self.status.state, Paused | Terminated) {
                    self.intervention = Some(origin);
                    self.pause_for(PauseCause::ExternalInput).await?;
                }
            }
            AdapterMessage::Received(step) => {
                let a = self
                    .attempt
                    .as_ref()
                    .filter(|a| a.step == step && a.dispatch.get().is_some())
                    .ok_or_else(invalid)?;
                a.progress.lock().unwrap().received = Some(true);
            }
            AdapterMessage::Invalidated { binding, scene } => {
                let a = self.attempt.as_ref().ok_or_else(invalid)?;
                let active = a.dispatch.get().ok_or_else(invalid)?;
                let revision = a
                    .bound
                    .get()
                    .ok_or_else(invalid)?
                    .request()
                    .target
                    .evidence
                    .source_revision;
                let kind = surface
                    .invalidation(binding, &scene, active, revision)
                    .map_err(|_| invalid())?;
                actuator.cancel(&active.step);
                self.interrupted(kind);
                self.cancel_work();
                self.status.generation_id += 1;
                self.status.scene_revision += 1;
                self.status.observation_id = None;
                self.last = None;
                self.client_observation = None;
                self.remote.view = None;
                let origin = self.proposal_origin();
                self.turn.as_mut().unwrap().origin = origin.clone();
                self.authority.commit(origin.clone());
                if let Some(brain) = &mut self.dialogue {
                    brain.replan(origin.clone(), self.status.scene_revision);
                }
                self.remote.registry.replan(origin);
                self.drain_cancelled(false, ModelError::Cancelled.into())
                    .await?;
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn registered_read_scope_and_derived_view_do_not_allocate_frames() {
    use crate::{
        desktop::FakeDesktop,
        host::DeliveredView,
        models::routing::{RoutingConfig, build_models},
    };
    let driver = Arc::new(FakeDesktop::new());
    let control = start_control(
        ControlConfig::default(),
        driver.clone(),
        Arc::new(crate::overlay::FakeOverlay::new()),
        None,
        build_models(&RoutingConfig::default()).unwrap(),
    )
    .await
    .unwrap();
    let reply = control
        .request(ExternalRequest::RegisterClient)
        .await
        .unwrap();
    let wire = serde_json::to_vec(&reply).unwrap();
    assert_eq!(
        serde_json::from_slice::<ExternalReply>(&wire).unwrap(),
        reply
    );
    let ExternalReply::Registered(caps) = reply else {
        panic!()
    };
    let client = caps.client_scope;
    let scope = control.observation_access(client).await.unwrap();
    assert_eq!(scope.binding, driver.binding());
    assert!(driver.observations().is_empty());
    let frame = control.observe(Default::default()).await.unwrap();
    let roi = Rect {
        x: 2,
        y: 3,
        width: 80,
        height: 60,
    };
    let view = DeliveredView {
        view_id: ViewId(100),
        roi,
        raster: (40, 30),
    };
    let delivered = control
        .delivered_view(client, frame.observation_id, Some(view))
        .await
        .unwrap();
    assert_eq!(delivered.source.observation_id.get(), frame.observation_id);
    assert_eq!(delivered.crop, roi);
    assert_eq!(delivered.delivered_raster, view.raster);
    assert_eq!(driver.observations().len(), 1);
    control
        .request(ExternalRequest::RetireClient { client })
        .await
        .unwrap();
    assert!(control.observation_access(client).await.is_err());
    control.stop().await.unwrap();
}
