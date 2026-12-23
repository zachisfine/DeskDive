use std::{
    io,
    sync::{Arc, Mutex},
};

use futures::{TryFutureExt, future::BoxFuture};

use super::{
    ExternalHost, ExternalReply, ExternalRequest, Host, HostError, HostObservation,
    IPC_PROTOCOL_VERSION, ObserveResult, ObserveToken, SubmissionOutcome, observation::crop,
};
use crate::{
    control::{CommandOutcome, ControlStatus, Envelope, GrantOwner, SessionResetOutcome, Update},
    daemon::{DaemonIpc, ExternalIpcRequest, IpcRequest, IpcResponse},
    desktop::{CaptureRequest, Rect},
};

pub(crate) const EXTERNAL_UNSUPPORTED: &str = "external operations unsupported";

#[derive(Clone)]
pub struct IpcHost {
    ipc: Arc<dyn DaemonIpc>,
    submit_peer: Arc<Mutex<SubmitPeer>>,
    // Pin the initial negotiation even if a later read sees a replacement.
    prompt_peer: Arc<std::sync::OnceLock<(uuid::Uuid, bool)>>,
    // Status probes may discover a replacement daemon. Never rebind an
    // existing external client or its mutation IDs to that replacement.
    external_nonce: Arc<tokio::sync::OnceCell<uuid::Uuid>>,
}

#[derive(Default)]
struct SubmitPeer {
    nonce: Option<uuid::Uuid>,
    options: Arc<tokio::sync::OnceCell<()>>,
}

impl IpcHost {
    pub fn new(ipc: Arc<dyn DaemonIpc>) -> Self {
        Self {
            ipc,
            submit_peer: Default::default(),
            prompt_peer: Default::default(),
            external_nonce: Default::default(),
        }
    }

    /// Only an absent listener permits starting a standalone owner.
    pub async fn attach(ipc: Arc<dyn DaemonIpc>) -> Result<Option<Self>, HostError> {
        let host = Self::new(ipc);
        match host.status().await {
            Ok(_) => Ok(Some(host)),
            Err(HostError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn ipc_request(&self, request: IpcRequest) -> Result<IpcResponse, HostError> {
        let external = matches!(request, IpcRequest::External(_));
        let submitting = matches!(
            request,
            IpcRequest::PromptWithReport { .. }
                | IpcRequest::Prompt { .. }
                | IpcRequest::Submit { .. }
                | IpcRequest::SubmitWithOptions { .. }
                | IpcRequest::External(ExternalIpcRequest {
                    request: ExternalRequest::Act { .. }
                        | ExternalRequest::Annotate { .. }
                        | ExternalRequest::BeginTurn { .. }
                        | ExternalRequest::Finish { .. }
                        | ExternalRequest::ReleaseAll
                        | ExternalRequest::Release { .. }
                        | ExternalRequest::TakeCommand { .. }
                        | ExternalRequest::Companion { .. },
                    ..
                })
        );
        let reply = self.ipc.request(request).await;
        if submitting
            && let Err(error) = &reply
            && matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            )
        {
            return Err(HostError::Unavailable(format!(
                "IPC submission reply lost ({error}). Outcome unknown. Check status before retrying."
            )));
        }
        if external
            && (matches!(&reply, Ok(IpcResponse::Error { code, .. }) if matches!(code.as_str(), "unknown_variant" | "invalid_data"))
                || matches!(&reply, Err(e) if matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData)))
        {
            return Err(HostError::ProtocolMismatch(EXTERNAL_UNSUPPORTED.into()));
        }
        self.check_reply(reply).await
    }

    async fn check_reply(&self, reply: io::Result<IpcResponse>) -> Result<IpcResponse, HostError> {
        let response = reply.map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                HostError::Unavailable(
                    "IPC request timed out. Outcome unknown. Check status before retrying.".into(),
                )
            } else {
                HostError::Io(e)
            }
        })?;
        match response {
            IpcResponse::Busy { owner } => Err(HostError::Busy(owner)),
            IpcResponse::Error { code, message } => Err(match code.as_str() {
                "protocol_mismatch" => HostError::ProtocolMismatch(message),
                "invalid_request" | "invalid_data" => HostError::Invalid(message),
                "blocked" => {
                    // A read-only status query is safe even after a failed mutation.
                    match self.ipc.request(IpcRequest::Status).await? {
                        IpcResponse::Status(status) => HostError::Blocked(status.session.state),
                        _ => HostError::Unavailable(message),
                    }
                }
                _ => HostError::Unavailable(message),
            }),
            reply => Ok(reply),
        }
    }

    async fn legacy_observation(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<ObserveResult, HostError> {
        let Some(roi) = roi else {
            return self.observe(request, None).await.map(ObserveResult::Full);
        };
        // ObserveRoi used to validate the crop but send the entire display.
        // Keep legacy decoding and scaling out of the normal path.
        let max_size = request.max_size.take();
        let mut obs = self.observe(request.clone(), Some(roi)).await?;
        let bounds = obs.bounds;
        if roi.width == 0
            || roi.height == 0
            || !bounds.contains(roi.x, roi.y)
            || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
            || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
        {
            return Err(crate::control::ControlError::InvalidRoi {
                monitor_id: request.monitor_id,
                bounds,
            }
            .into());
        }
        tokio::task::spawn_blocking(move || {
            let frame = image::load_from_memory(&obs.image)?.into_rgba8();
            let cropped = crop(&frame, bounds, roi, max_size);
            obs.image.clear();
            image::codecs::jpeg::JpegEncoder::new(&mut obs.image).encode_image(&cropped)?;
            Ok::<_, image::ImageError>(ObserveResult::Full(obs))
        })
        .await
        .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
        .map_err(|e| HostError::Unavailable(e.to_string()))
    }

    pub async fn daemon_status(&self) -> Result<crate::daemon::DaemonStatus, HostError> {
        match self.ipc_request(IpcRequest::StatusCurrent).await? {
            IpcResponse::Status(status) => {
                let Some(instance) = status
                    .instance
                    .as_ref()
                    .filter(|i| i.protocol_version == IPC_PROTOCOL_VERSION)
                else {
                    return Err(HostError::ProtocolMismatch(format!(
                        "Upgrade daemon to IPC v{IPC_PROTOCOL_VERSION}"
                    )));
                };
                self.prompt_peer
                    .get_or_init(|| (instance.nonce, status.prompt_report));
                // Each request reconnects. The same endpoint can now belong to an older daemon.
                let mut peer = self.submit_peer.lock().unwrap();
                if peer.nonce != Some(instance.nonce) {
                    peer.nonce = Some(instance.nonce);
                    peer.options = Arc::default();
                }
                Ok(status)
            }
            _ => Err(HostError::Unavailable(
                "Unexpected IPC status response".into(),
            )),
        }
    }

    /// Send exactly one mutation. Only a peer that did not advertise reports
    /// on initial attachment receives the legacy request.
    pub async fn prompt(
        &self,
        text: String,
    ) -> Result<
        (
            Option<CommandOutcome>,
            Option<crate::control::FailureDetail>,
        ),
        HostError,
    > {
        if self.prompt_peer.get().is_none() {
            self.daemon_status().await?;
        }
        let &(nonce, supported) = self.prompt_peer.get().expect("negotiated status");
        if self.submit_peer.lock().unwrap().nonce != Some(nonce) {
            return Err(HostError::ProtocolMismatch(
                "daemon instance changed".into(),
            ));
        }
        if !supported {
            return Ok((self.command(IpcRequest::Prompt { text }).await?, None));
        }
        match self
            .ipc_request(IpcRequest::PromptWithReport { text, nonce })
            .await?
        {
            IpcResponse::PromptReport { outcome, failure } => Ok((Some(outcome), failure)),
            _ => Err(HostError::ProtocolMismatch(
                "Unexpected IPC prompt response".into(),
            )),
        }
    }

    /// Session controls and older v2 daemons only acknowledge acceptance.
    pub async fn command(&self, request: IpcRequest) -> Result<Option<CommandOutcome>, HostError> {
        if !matches!(
            request,
            IpcRequest::Prompt { .. } | IpcRequest::Pause | IpcRequest::Resume | IpcRequest::Stop
        ) {
            return Err(HostError::Invalid("Expected session command".into()));
        }
        match self.ipc_request(request).await? {
            IpcResponse::CommandOutcome(outcome) => Ok(Some(outcome)),
            IpcResponse::Accepted => Ok(None),
            _ => Err(HostError::Unavailable(
                "Unexpected IPC command response".into(),
            )),
        }
    }
}

impl ExternalHost for IpcHost {
    fn request(&self, request: ExternalRequest) -> BoxFuture<'_, Result<ExternalReply, HostError>> {
        Box::pin(async move {
            request.validate_selectors()?;
            let nonce = *self
                .external_nonce
                .get_or_try_init(|| async {
                    let known = self.submit_peer.lock().unwrap().nonce;
                    if let Some(nonce) = known {
                        return Ok::<_, HostError>(nonce);
                    }
                    Ok(self.daemon_status().await?.instance.unwrap().nonce)
                })
                .await?;
            if self.submit_peer.lock().unwrap().nonce != Some(nonce) {
                return Err(HostError::ProtocolMismatch(
                    "daemon instance changed".into(),
                ));
            }
            let semantic = matches!(
                request,
                ExternalRequest::Observe {
                    include_image: false,
                    ..
                }
            );
            let response = self
                .ipc_request(IpcRequest::External(ExternalIpcRequest { nonce, request }))
                .await;
            match response {
                Ok(IpcResponse::External(reply))
                    if !semantic || matches!(reply, ExternalReply::Semantic(_)) =>
                {
                    Ok(reply)
                }
                Err(e) => Err(e),
                _ => Err(HostError::ProtocolMismatch(
                    "Unexpected external reply".into(),
                )),
            }
        })
    }
}

impl Host for IpcHost {
    fn external(&self) -> Option<&dyn ExternalHost> {
        Some(self)
    }

    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move { Ok(self.daemon_status().await?.session) })
    }

    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            let req = match roi {
                Some(roi) => IpcRequest::ObserveRoi { request, roi },
                None => IpcRequest::Observe(request),
            };
            full_observation(self.ipc_request(req).await?)
        })
    }

    fn observe_since(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<ObserveToken>,
    ) -> BoxFuture<'_, Result<ObserveResult, HostError>> {
        Box::pin(async move {
            let reply = self
                .ipc
                .request(IpcRequest::ObserveSince {
                    request: request.clone(),
                    roi,
                    since,
                })
                .await;
            // Earlier v2 listeners can also close the stream on an unknown variant.
            // Only this read-only operation can fall back. Never retry a timeout.
            if matches!(&reply, Ok(IpcResponse::Error { code, .. }) if matches!(code.as_str(), "protocol_mismatch" | "unavailable"))
                || matches!(&reply, Err(e) if e.kind() == io::ErrorKind::UnexpectedEof)
            {
                return self.legacy_observation(request, roi).await;
            }
            match self.check_reply(reply).await? {
                IpcResponse::ObservationUnchanged {
                    observation_id,
                    bounds,
                    monitors,
                    active_window,
                    pointer,
                    digest,
                } => Ok(ObserveResult::Unchanged {
                    observation_id,
                    bounds,
                    monitors,
                    active_window,
                    pointer,
                    digest,
                }),
                reply => full_observation(reply).map(ObserveResult::Full),
            }
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            match self
                .ipc_request(IpcRequest::Submit {
                    envelope,
                    update,
                    owner,
                })
                .await?
            {
                IpcResponse::Submitted(outcome) => Ok(outcome),
                _ => Err(HostError::ProtocolMismatch(
                    "Expected a typed IPC v2 submission outcome".into(),
                )),
            }
        })
    }

    fn submit_with_options(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
        options: super::SubmitOptions,
    ) -> BoxFuture<'_, Result<super::SubmitReply, HostError>> {
        Box::pin(async move {
            if options == super::SubmitOptions::default() {
                return Ok(super::SubmitReply {
                    outcome: self.submit(owner, envelope, update).await?,
                    observation: None,
                });
            }
            options.validate(owner, &update)?;
            let supported = self.submit_peer.lock().unwrap().options.clone();
            supported
                .get_or_try_init(|| async {
                    match self.ipc.request(IpcRequest::SubmitCapabilities).await {
                        Ok(IpcResponse::SubmitCapabilities { options: true }) => Ok(()),
                        Err(error)
                            if !matches!(
                                error.kind(),
                                io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                            ) =>
                        {
                            Err(HostError::Unavailable(format!(
                                "Submission capability check failed ({error}). No action sent."
                            )))
                        }
                        _ => Err(HostError::Unavailable(
                            "Submission options unsupported by daemon. No action sent.".into(),
                        )),
                    }
                })
                .await?;
            // A lost reply is uncertain. Never fall back to Submit after dispatch.
            match self
                .ipc_request(IpcRequest::SubmitWithOptions {
                    envelope,
                    update,
                    owner,
                    options,
                })
                .await?
            {
                IpcResponse::SubmittedWithOptions(reply) => Ok(reply),
                _ => Err(HostError::ProtocolMismatch(
                    "Expected IPC v2 submission with options".into(),
                )),
            }
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Pause).map_ok(drop))
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Resume).map_ok(drop))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Stop).map_ok(drop))
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            match self.ipc_request(IpcRequest::ResetSession).await? {
                IpcResponse::Reset(outcome) => Ok(outcome),
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC reset response".into(),
                )),
            }
        })
    }
}

fn full_observation(reply: IpcResponse) -> Result<HostObservation, HostError> {
    match reply {
        IpcResponse::Observation {
            observation_id,
            bounds,
            image,
            monitors,
            active_window,
            pointer,
        } if !image.is_empty() => Ok(HostObservation {
            observation_id,
            bounds,
            image,
            monitors,
            active_window,
            pointer,
        }),
        _ => Err(HostError::Unavailable(
            "Unexpected IPC observation response".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{host::ClientId, mcp::Dispatcher};
    use serde_json::json;

    struct OldDaemon;
    impl DaemonIpc for OldDaemon {
        fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
            Box::pin(async move {
                match request {
                    IpcRequest::StatusCurrent => Ok(IpcResponse::Status(serde_json::from_value(json!({
                        "session":{"state":"ready","session_id":"old","generation_id":1,"next_seq":1,"scene_revision":0},
                        "instance":{"pid":1,"protocol_version":2,"nonce":uuid::Uuid::nil()}
                    })).unwrap())),
                    IpcRequest::External(ExternalIpcRequest { request: ExternalRequest::RegisterClient, .. }) =>
                        Err(io::ErrorKind::UnexpectedEof.into()),
                    _ => panic!("unexpected legacy fallback: {request:?}"),
                }
            })
        }
    }

    #[tokio::test]
    async fn semantic_only_fails_closed_on_a_legacy_daemon() {
        let host = IpcHost::new(Arc::new(OldDaemon));
        let invalid = ExternalRequest::Observe {
            client: ClientId(uuid::Uuid::nil()),
            include_image: false,
            monitor_id: Some("left".into()),
            roi: None,
            max_size: None,
            since_observation_id: None,
        };
        assert!(matches!(
            host.request(invalid).await,
            Err(HostError::Invalid(_))
        ));
        assert!(host.external_nonce.get().is_none());
        let dispatcher = Dispatcher::new(&host);
        let response = dispatcher
            .dispatch(json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"desktop_observe","arguments":{"include_image":false}}
            }))
            .await
            .unwrap();
        assert_eq!(response["error"]["code"], -32000);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("semantic_only")
        );
        assert!(response.get("result").is_none());
    }
}
