use futures::future::BoxFuture;
use image::codecs::jpeg::JpegEncoder;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::{
    ExternalHost, ExternalReply, ExternalRequest, Host, HostError, HostObservation, ObserveResult,
    ObserveToken, Rejection, SubmissionOutcome, observation::Observations,
};
use crate::{
    control::{
        ControlError, ControlHandle, ControlStatus, Envelope, GrantOwner, ResultMsg,
        SessionResetOutcome, SessionResetReason, SessionState, Update,
    },
    desktop::{CaptureRequest, FRAME_HISTORY_BYTES, Observation, Rect},
};

#[derive(Clone, Debug)]
pub struct LocalHost {
    control: ControlHandle,
    jpeg_encodes: Arc<AtomicU64>,
    monitor_id: Option<String>,
    observations: Arc<Observations>,
}

impl LocalHost {
    pub fn new(control: ControlHandle) -> Self {
        Self {
            control,
            jpeg_encodes: Default::default(),
            monitor_id: None,
            observations: Default::default(),
        }
    }

    /// Actual JPEG encoder invocations across clones of this host.
    pub fn jpeg_encodes(&self) -> u64 {
        self.jpeg_encodes.load(Ordering::Relaxed)
    }

    pub fn with_monitor(mut self, monitor_id: Option<String>) -> Self {
        self.monitor_id = monitor_id;
        self
    }

    /// Use a native semantic provider with the same limits as the platform default.
    pub fn with_semantic_provider(
        mut self,
        provider: Arc<dyn crate::desktop::semantic::SemanticProvider>,
    ) -> Self {
        self.observations = Arc::new(Observations::with_provider(provider));
        self
    }

    /// Preserve native geometry and pixels for local consumers (pointer checks,
    /// differential capture). Validate the crop before publishing its frame ID.
    pub async fn capture(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<Observation, HostError> {
        request.monitor_id = self.monitor(request.monitor_id);
        match roi {
            Some(roi) => self.control.observe_roi(request, roi).await,
            None => self.control.observe(request).await,
        }
        .map_err(|error| match error {
            ControlError::Blocked(state) => HostError::Blocked(state),
            other => HostError::Control(other),
        })
    }

    pub(super) async fn capture_view(
        &self,
        request: &CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<Observation, HostError> {
        let mut capture = request.clone();
        if roi.is_some() {
            // The action frame remains the full display. Resize only after cropping.
            capture.max_size = None;
        }
        self.capture(capture, roi).await
    }

    pub(super) async fn render(
        &self,
        obs: Observation,
        request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<ObserveToken>,
    ) -> Result<(ObserveResult, ObserveToken, (u32, u32)), HostError> {
        let encodes = self.jpeg_encodes.clone();
        tokio::task::spawn_blocking(move || {
            let cropped =
                roi.map(|r| super::observation::crop(&obs.frame, obs.bounds, r, request.max_size));
            let pixels = cropped.as_ref().unwrap_or(&obs.frame);
            let raster = pixels.dimensions();
            let token = ObserveToken::from_frame(&obs, request, roi, pixels);
            let result = if since.as_ref() == Some(&token) {
                ObserveResult::Unchanged {
                    observation_id: obs.observation_id,
                    bounds: obs.bounds,
                    monitors: obs.monitors,
                    active_window: obs.active_window,
                    pointer: obs.pointer,
                    digest: token.raw_digest,
                }
            } else {
                let mut full = encode(obs, cropped, &encodes)?;
                full.attach_token(&token)?;
                ObserveResult::Full(full)
            };
            Ok((result, token, raster))
        })
        .await
        .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
    }

    fn monitor(&self, selected: Option<String>) -> Option<String> {
        selected.or_else(|| self.monitor_id.clone())
    }

    pub fn control(&self) -> &ControlHandle {
        &self.control
    }
}

impl ExternalHost for LocalHost {
    fn request(&self, request: ExternalRequest) -> BoxFuture<'_, Result<ExternalReply, HostError>> {
        Box::pin(async move {
            request.validate_selectors()?;
            match request {
                ExternalRequest::Observe {
                    client,
                    include_image: false,
                    ..
                } => self.observations.semantic(&self.control, client).await,
                ExternalRequest::Observe {
                    client,
                    monitor_id,
                    roi,
                    max_size,
                    since_observation_id,
                    ..
                } => {
                    let request = CaptureRequest {
                        monitor_id: self.monitor(monitor_id),
                        max_size,
                    };
                    self.observations
                        .image(self, client, request, roi, since_observation_id, None)
                        .await
                }
                ExternalRequest::Crop {
                    client,
                    source,
                    roi,
                    max_size,
                } => {
                    let request = CaptureRequest {
                        monitor_id: None,
                        max_size,
                    };
                    self.observations
                        .image(self, client, request, Some(roi), None, Some(source))
                        .await
                }
                ExternalRequest::RegisterClient => {
                    let ExternalReply::Registered(mut caps) = self.control.request(request).await?
                    else {
                        return Err(HostError::ProtocolMismatch("Expected registration".into()));
                    };
                    self.observations.negotiate(&self.control, &mut caps).await;
                    Ok(ExternalReply::Registered(caps))
                }
                ExternalRequest::Act {
                    client, ref action, ..
                } if action.options.return_observation
                    && self.observations.cropped(client, action.observation) =>
                {
                    Err(HostError::Invalid(
                        "After a crop, omit return_observation and use desktop_observe with roi."
                            .into(),
                    ))
                }
                // Owner serializes reservations and settlement. Its control channel
                // remains live during a Hold, including Release and GetResult.
                _ => self.control.request(request).await,
            }
        })
    }
}

impl Host for LocalHost {
    fn external(&self) -> Option<&dyn ExternalHost> {
        Some(self)
    }

    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move { Ok(self.control.client_status().await?.0) })
    }

    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            let obs = self.capture(request, roi).await?;
            let encodes = self.jpeg_encodes.clone();
            tokio::task::spawn_blocking(move || encode(obs, None, &encodes))
                .await
                .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
        })
    }

    fn observe_since(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<ObserveToken>,
    ) -> BoxFuture<'_, Result<ObserveResult, HostError>> {
        Box::pin(async move {
            request.monitor_id = self.monitor(request.monitor_id);
            let obs = self.capture_view(&request, roi).await?;
            let (result, _, _) = self.render(obs, request, roi, since).await?;
            Ok(result)
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            Ok(self
                .submit_with_options(owner, envelope, update, super::SubmitOptions::default())
                .await?
                .outcome)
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
            options.validate(owner, &update)?;
            // An omitted wire owner must never bypass the execution grant.
            let mut res = self
                .control
                .submit_with_options(
                    Some(owner.unwrap_or(GrantOwner::Cli)),
                    envelope,
                    update,
                    options,
                )
                .await;
            let frame = res.as_mut().ok().and_then(|(_, frame)| frame.take());
            let outcome = match res {
                Err(ControlError::Busy(holder)) => Err(HostError::Busy(holder)),
                Err(ControlError::Blocked(state)) => {
                    Ok(SubmissionOutcome::Rejected(Rejection::Blocked(state)))
                }
                Err(ControlError::Desktop(crate::desktop::DesktopError::Unavailable(reason))) => {
                    Err(HostError::Unavailable(reason))
                }
                Err(ControlError::InvalidRequest(msg)) => {
                    Ok(SubmissionOutcome::Rejected(Rejection::Invalid(msg)))
                }
                Err(ControlError::InvalidRoi { .. }) => Ok(SubmissionOutcome::Rejected(
                    Rejection::Invalid("invalid roi".into()),
                )),
                Err(err) => Ok(SubmissionOutcome::Rejected(Rejection::Failed(
                    err.to_string(),
                ))),
                Ok((msg, _)) => {
                    let (pending, state) = if matches!(msg, ResultMsg::Nack { .. }) {
                        let (st, _) = self.control.client_status().await?;
                        (st.review_id, st.state)
                    } else {
                        (None, SessionState::Ready)
                    };
                    Ok(SubmissionOutcome::from_result(msg, pending, state))
                }
            }?;
            // Bound optional feedback before encoding, without losing the applied outcome.
            let observation = if options.return_observation
                && matches!(outcome, SubmissionOutcome::Applied { .. })
                && let Some(frame) = frame
            {
                inline_observation(frame, self.jpeg_encodes.clone()).await
            } else {
                None
            };
            Ok(super::SubmitReply {
                outcome,
                observation,
            })
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.pause().await?) })
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.resume().await?) })
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.stop().await?) })
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            Ok(self
                .control
                .reset_session(SessionResetReason::UserRequested)
                .await?)
        })
    }
}

pub(crate) async fn inline_observation(
    frame: Observation,
    encodes: Arc<AtomicU64>,
) -> Option<HostObservation> {
    if frame.frame.len() > FRAME_HISTORY_BYTES {
        return None;
    }
    tokio::task::spawn_blocking(move || encode(frame, None, &encodes))
        .await
        .ok()?
        .ok()
}

fn encode(
    obs: Observation,
    cropped: Option<image::RgbaImage>,
    encodes: &AtomicU64,
) -> Result<HostObservation, HostError> {
    let mut image = Vec::new();
    encodes.fetch_add(1, Ordering::Relaxed);
    JpegEncoder::new(&mut image)
        .encode_image(cropped.as_ref().unwrap_or(&obs.frame))
        .map_err(|e| HostError::Unavailable(e.to_string()))?;
    Ok(HostObservation {
        observation_id: obs.observation_id,
        bounds: obs.bounds,
        image,
        monitors: obs.monitors,
        active_window: obs.active_window,
        pointer: obs.pointer,
    })
}

#[cfg(test)]
pub(crate) async fn test_host() -> (LocalHost, Arc<crate::desktop::FakeDesktop>) {
    use crate::{
        control::{ControlConfig, start_control},
        desktop::{FakeDesktop, MonitorInfo},
        models::routing::{RoutingConfig, build_models},
        overlay::FakeOverlay,
    };
    let desktop = Arc::new(
        FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "left".into(),
            bounds: Rect {
                x: -40,
                y: -10,
                width: 80,
                height: 60,
            },
            scale_factor: 1.5,
            primary: true,
            work_area: None,
        }])
        .unwrap(),
    );
    let control = start_control(
        ControlConfig {
            max_hold_ms: 1000,
            ..Default::default()
        },
        desktop.clone(),
        Arc::new(FakeOverlay::new()),
        None,
        build_models(&RoutingConfig::default()).unwrap(),
    )
    .await
    .unwrap();
    (LocalHost::new(control), desktop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::CoordinateSpace;
    use crate::host::{AnnotationRequest, RequestId, RequestState};

    #[tokio::test]
    async fn crop_reuses_owner_raster_and_annotation_is_scoped_without_a_grant() {
        let (host, desktop) = test_host().await;
        let external = host.external().unwrap();
        let ExternalReply::Registered(caps) = external
            .request(ExternalRequest::RegisterClient)
            .await
            .unwrap()
        else {
            panic!()
        };
        let client = caps.client_scope;
        assert!(caps.operations.crop && caps.operations.annotate);
        let ExternalReply::Image {
            viewport: original, ..
        } = external
            .request(ExternalRequest::Observe {
                client,
                include_image: true,
                monitor_id: None,
                max_size: Some((40, 30)),
                roi: None,
                since_observation_id: None,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        let roi = Rect {
            x: -35,
            y: -5,
            width: 20,
            height: 10,
        };
        let crop = |client| ExternalRequest::Crop {
            client,
            source: original.source,
            roi,
            max_size: Some((5, 5)),
        };
        let ExternalReply::Registered(other) = external
            .request(ExternalRequest::RegisterClient)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(external.request(crop(other.client_scope)).await.is_err());
        let ExternalReply::Image {
            viewport,
            result: ObserveResult::Full(image),
        } = external.request(crop(client)).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(viewport.source, original.source);
        assert_ne!(viewport.view_id, original.view_id);
        assert_eq!(viewport.source_raster, (40, 30));
        assert_eq!(
            viewport.crop,
            Rect {
                x: 2,
                y: 2,
                width: 11,
                height: 6
            }
        );
        assert_eq!(viewport.delivered_raster, (5, 3));
        assert_eq!(
            image::load_from_memory(&image.image)
                .unwrap()
                .to_rgb8()
                .dimensions(),
            viewport.delivered_raster
        );
        assert_eq!(desktop.observations().len(), 1);
        let request_id = RequestId(1);
        let inline = ExternalRequest::Act {
            client,
            request_id,
            action: crate::host::ActRequest {
                observation: viewport.source,
                coordinates: CoordinateSpace::ViewNormalized(viewport.view_id),
                action: crate::host::ExternalAction::Update(Update::Ready(
                    crate::control::Action::Move {
                        target: crate::models::Target::Point(crate::desktop::NormPoint {
                            x: 0.0,
                            y: 0.0,
                        }),
                    },
                )),
                options: crate::host::SubmitOptions {
                    return_observation: true,
                    ..Default::default()
                },
            },
        };
        assert!(matches!(
            external.request(inline).await,
            Err(HostError::Invalid(_))
        ));
        let annotation = ExternalRequest::Annotate {
            client,
            request_id,
            annotation: AnnotationRequest {
                observation: viewport.source,
                coordinates: CoordinateSpace::SourceNormalized,
                changes: vec![],
            },
        };
        let outcome = external.request(annotation.clone()).await.unwrap();
        assert!(
            matches!(&outcome, ExternalReply::Result(RequestState::Submitted(reply))
            if matches!(reply.outcome, SubmissionOutcome::Applied { .. })),
            "{outcome:?}"
        );
        assert_eq!(external.request(annotation).await.unwrap(), outcome);
        assert_eq!(
            external
                .request(ExternalRequest::GetResult { client, request_id })
                .await
                .unwrap(),
            outcome
        );
        assert_eq!(host.status().await.unwrap().grant_owner, None);
        assert!(desktop.recorded().is_empty());
        host.stop().await.unwrap();
    }
}
