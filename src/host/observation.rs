//! Compare the exact viewport before JPEG quantization, independently of FrameGate.
use image::{DynamicImage, RgbaImage, imageops};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};
use xxhash_rust::xxh3::{xxh3_64, xxh3_128};

use super::{
    ClientId, DeliveredView, ExternalReply, HostCapabilities, HostError, HostObservation,
    LocalHost, ObservationAccess, ObserveToken,
};
use crate::{
    control::{ControlError, ControlHandle},
    desktop::{
        CaptureRequest, MonitorInfo, Observation, ObservationRef, Rect, ViewId, WindowInfo,
        semantic::{self, SemanticCoordinator, SemanticProvider, SemanticSnapshot, SnapshotLimits},
    },
    surface::SurfaceKind,
};

// Owner retains just the current client observation. A crop may borrow its
// pixels while resident, but must never extend the lifetime of the raster pool.
#[derive(Debug)]
struct ClientImage {
    client: ClientId,
    source: ObservationRef,
    generation: u64,
    topology: u64,
    captured_at: tokio::time::Instant,
    frame: Weak<RgbaImage>,
    monitors: Vec<MonitorInfo>,
    active_window: Option<WindowInfo>,
    token: ObserveToken,
}

impl ClientImage {
    fn retained(&self, source: ObservationRef, roi: Rect) -> Result<Observation, HostError> {
        if self.source != source {
            return Err(HostError::Invalid("stale_context".into()));
        }
        let bounds = self.token.bounds;
        if !bounds.contains(roi.x, roi.y)
            || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
            || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
        {
            return Err(ControlError::InvalidRoi {
                monitor_id: self.token.monitor_id.clone(),
                bounds,
            }
            .into());
        }
        Ok(Observation {
            observation_id: source.observation_id.get(),
            captured_at: self.captured_at,
            bounds,
            frame: self
                .frame
                .upgrade()
                .ok_or_else(|| HostError::Unavailable("observation_expired".into()))?,
            monitors: self.monitors.clone(),
            active_window: self.active_window.clone(),
            pointer: self.token.pointer,
        })
    }
}

struct SessionProvider {
    session_id: String,
    coordinator: Option<Arc<SemanticCoordinator>>,
}

pub(crate) struct SemanticSource {
    pub client: ClientId,
    pub access: ObservationAccess,
    coordinator: Arc<SemanticCoordinator>,
}

impl SemanticSource {
    pub async fn snapshot(&self) -> Result<SemanticSnapshot, crate::desktop::DesktopError> {
        self.coordinator
            .semantic_only(
                false,
                self.access.binding,
                self.access.topology_revision,
                &self.access.excluded_apps,
                SnapshotLimits {
                    nodes: 256,
                    depth: 16,
                    string_bytes: 16 * 1024,
                    timeout: crate::subprocess::STATELESS_TIMEOUT,
                },
            )
            .await?
            .ok_or_else(|| {
                crate::desktop::DesktopError::Unavailable("semantic_only unavailable".into())
            })
    }
}

#[derive(Default)]
pub(super) struct Observations {
    provider: Mutex<Option<SessionProvider>>,
    native: Option<Arc<dyn SemanticProvider>>,
    latest: Mutex<Option<ClientImage>>,
    next_view: AtomicU64,
}

impl std::fmt::Debug for Observations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observations").finish_non_exhaustive()
    }
}

impl Observations {
    pub(super) fn with_provider(provider: Arc<dyn SemanticProvider>) -> Self {
        Self {
            native: Some(provider),
            ..Self::default()
        }
    }

    pub(super) fn cropped(&self, client: ClientId, source: ObservationRef) -> bool {
        self.latest.lock().unwrap().as_ref().is_some_and(|view| {
            view.client == client
                && view.source == source
                && view.token.roi.is_some_and(|roi| roi != view.token.bounds)
        })
    }

    fn provider(&self, access: &ObservationAccess) -> Option<Arc<SemanticCoordinator>> {
        if access.binding.kind != SurfaceKind::Native {
            return None;
        }
        let mut slot = self.provider.lock().unwrap();
        if slot
            .as_ref()
            .is_none_or(|p| p.session_id != access.session_id)
        {
            *slot = Some(SessionProvider {
                session_id: access.session_id.clone(),
                coordinator: self
                    .native
                    .clone()
                    .map(SemanticCoordinator::new)
                    .or_else(|| semantic::platform(access.clock_origin))
                    .map(Arc::new),
            });
        }
        slot.as_ref()?.coordinator.clone()
    }

    pub(super) async fn negotiate(&self, control: &ControlHandle, caps: &mut HostCapabilities) {
        if caps.operations.observe
            && let Ok(access) = control.observation_access(caps.client_scope).await
        {
            caps.operations.crop =
                access.binding.kind != SurfaceKind::Native || access.excluded_apps.is_empty();
            caps.operations.semantic_only = self.provider(&access).is_some();
        }
    }

    pub(super) async fn semantic(
        &self,
        control: &ControlHandle,
        client: ClientId,
    ) -> Result<ExternalReply, HostError> {
        let access = control.observation_access(client).await?;
        let unavailable = || HostError::Unavailable("semantic_only unavailable".into());
        let coordinator = self.provider(&access).ok_or_else(unavailable)?;
        let source = SemanticSource {
            client,
            access,
            coordinator,
        };
        let snapshot = source.snapshot().await.map_err(|_| unavailable())?;
        control.publish_semantic(source, snapshot.clone()).await?;
        Ok(ExternalReply::Semantic(snapshot))
    }

    pub(super) async fn image(
        &self,
        host: &LocalHost,
        client: ClientId,
        mut request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<u64>,
        source: Option<ObservationRef>,
    ) -> Result<ExternalReply, HostError> {
        if matches!(request.max_size, Some((0, _) | (_, 0)))
            || request
                .monitor_id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
            || roi.is_some_and(|r| r.width == 0 || r.height == 0)
        {
            return Err(HostError::Invalid("Invalid capture region or size".into()));
        }
        let control = host.control();
        let access = control.observation_access(client).await?;
        let (retained, since) = {
            let latest = self.latest.lock().unwrap();
            let view = latest.as_ref().filter(|v| {
                v.client == client
                    && v.generation == access.generation_id
                    && v.topology == access.topology_revision
            });
            if let (Some(source), Some(roi)) = (source, roi) {
                // Only fresh native captures can re-prove app coverage.
                if access.binding.kind == SurfaceKind::Native && !access.excluded_apps.is_empty() {
                    return Err(HostError::Unavailable(
                        "Crop requires a fresh observation".into(),
                    ));
                }
                let view = view.ok_or_else(|| HostError::Invalid("stale_context".into()))?;
                request.monitor_id.clone_from(&view.token.monitor_id);
                (Some(view.retained(source, roi)?), None)
            } else {
                let token = view
                    .filter(|v| Some(v.source.observation_id.get()) == since)
                    .map(|v| v.token.clone());
                (None, token)
            }
        };
        // A retained crop uses the adapter's source raster, including its
        // region seams. Apply client sizing only when rendering the view.
        let size_at_delivery = access.binding.kind != SurfaceKind::Native
            && roi.is_none()
            && request.max_size.is_some();
        let obs = match retained {
            Some(obs) => obs,
            None if size_at_delivery => {
                let mut capture = request.clone();
                capture.max_size = None;
                host.capture(capture, None).await?
            }
            None => host.capture_view(&request, roi).await?,
        };
        let render_roi = if size_at_delivery {
            Some(obs.bounds)
        } else {
            roi
        };
        let (result, token, raster) = host.render(obs.clone(), request, render_roi, since).await?;
        let current = control.observation_access(client).await?;
        if current.generation_id != access.generation_id
            || current.binding != access.binding
            || current.session_id != access.session_id
            || (source.is_some() && current != access)
        {
            return Err(HostError::Unavailable("stale_context".into()));
        }
        let delivered = DeliveredView {
            view_id: ViewId(self.next_view.fetch_add(1, Ordering::Relaxed) + 1),
            roi: roi.unwrap_or(obs.bounds),
            raster,
        };
        let viewport = control
            .delivered_view(client, obs.observation_id, Some(delivered))
            .await?;
        *self.latest.lock().unwrap() = Some(ClientImage {
            client,
            source: viewport.source,
            generation: current.generation_id,
            topology: viewport.topology_revision,
            captured_at: obs.captured_at,
            frame: Arc::downgrade(&obs.frame),
            monitors: obs.monitors,
            active_window: obs.active_window,
            token,
        });
        Ok(ExternalReply::Image { result, viewport })
    }
}

impl ObserveToken {
    pub(super) fn from_frame(
        obs: &Observation,
        request: CaptureRequest,
        roi: Option<Rect>,
        viewport: &RgbaImage,
    ) -> Self {
        // Named fields disambiguate optional metadata. Hash the two raster sizes
        // too: identical bytes can represent differently shaped images.
        let topology = rmp_serde::to_vec_named(&(
            &obs.monitors,
            obs.frame.dimensions(),
            viewport.dimensions(),
        ))
        .expect("monitor metadata is serializable");
        Self {
            monitor_id: request.monitor_id,
            bounds: obs.bounds,
            topology_hash: xxh3_64(&topology),
            roi,
            max_size: request.max_size,
            active_window_key: obs.active_window.as_ref().map(|window| {
                let bytes =
                    rmp_serde::to_vec_named(window).expect("window metadata is serializable");
                format!("{:032x}", xxh3_128(&bytes))
            }),
            pointer: obs.pointer,
            raw_digest: xxh3_128(viewport.as_raw()),
        }
    }
}

// IPC v2's full observation has only a JPEG and desktop metadata. A private
// APP15 segment after JFIF keeps it a decodable JPEG and the server stateless.
// Only differential reads emit this segment. Never send it on to the model.
const TAG: &[u8] = b"DeskDive\x01";
const MAX_TOKEN: usize = 1024;

fn after_jfif(jpeg: &[u8]) -> Option<usize> {
    jpeg.starts_with(&[0xff, 0xd8, 0xff, 0xe0]).then_some(())?;
    Some(4 + usize::from(u16::from_be_bytes(jpeg.get(4..6)?.try_into().ok()?)))
}

impl HostObservation {
    pub(super) fn attach_token(&mut self, token: &ObserveToken) -> Result<(), HostError> {
        let bytes =
            rmp_serde::to_vec_named(token).map_err(|e| HostError::Unavailable(e.to_string()))?;
        if bytes.len() > MAX_TOKEN {
            return Ok(());
        }
        let at = after_jfif(&self.image).expect("JPEG encoder writes JFIF");
        let len = (2 + TAG.len() + bytes.len()) as u16;
        let marker = [0xff, 0xef]
            .into_iter()
            .chain(len.to_be_bytes())
            .chain(TAG.iter().copied())
            .chain(bytes);
        self.image.splice(at..at, marker);
        Ok(())
    }

    /// Recover the comparison key, leaving just the original JPEG. Legacy
    /// observations have no key and must be treated as full images.
    pub fn take_observe_token(&mut self) -> Option<ObserveToken> {
        let at = after_jfif(&self.image)?;
        let segment = self.image.get(at..)?.strip_prefix(&[0xff, 0xef])?;
        let len = usize::from(u16::from_be_bytes(segment.get(..2)?.try_into().ok()?));
        let bytes = segment.get(2..len)?.strip_prefix(TAG)?;
        if bytes.len() > MAX_TOKEN {
            return None;
        }
        let token = rmp_serde::from_slice(bytes).ok()?;
        self.image.drain(at..at + 2 + len);
        Some(token)
    }
}

// Source bounds are virtual pixels. Some capture backends return a smaller
// raster, so project the two edges separately and include partial pixels.
pub(super) fn crop(
    frame: &RgbaImage,
    bounds: Rect,
    roi: Rect,
    max_size: Option<(u32, u32)>,
) -> RgbaImage {
    let axis = |offset: u32, extent: u32, source: u32, pixels: u32| {
        let scale = |n| u64::from(n) * u64::from(pixels);
        let start = scale(offset) / u64::from(source);
        let end = scale(offset + extent).div_ceil(u64::from(source));
        (start as u32, (end - start) as u32)
    };
    let (x, width) = axis(
        roi.x.abs_diff(bounds.x),
        roi.width,
        bounds.width,
        frame.width(),
    );
    let (y, height) = axis(
        roi.y.abs_diff(bounds.y),
        roi.height,
        bounds.height,
        frame.height(),
    );
    let cropped = imageops::crop_imm(frame, x, y, width, height).to_image();
    if let Some((w, h)) = max_size
        && (width > w || height > h)
    {
        return DynamicImage::ImageRgba8(cropped)
            .resize(w, h, imageops::FilterType::Triangle)
            .into_rgba8();
    }
    cropped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{
            DesktopError, EntryEvidence, SemanticSnapshot, WindowIdentity,
            semantic::SemanticProvider,
        },
        host::{ExternalHost, ExternalRequest, local::test_host},
        surface::SurfaceBindingRef,
    };
    use futures::future::BoxFuture;
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Provider {
        started: Notify,
        finish: Notify,
    }

    impl SemanticProvider for Provider {
        fn snapshot<'a>(
            &'a self,
            binding: SurfaceBindingRef,
            topology_revision: u64,
            _: &'a [String],
            _: SnapshotLimits,
        ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
            Box::pin(async move {
                self.started.notify_one();
                self.finish.notified().await;
                Ok(SemanticSnapshot {
                    binding,
                    sampled_mono_us: 42,
                    topology_revision,
                    window: WindowIdentity {
                        id: "w".into(),
                        app: Some("editor".into()),
                        process_id: None,
                        lifetime: None,
                    },
                    nodes: vec![],
                    truncated: false,
                })
            })
        }

        fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
            panic!("snapshot must not consume the entry slot")
        }
    }

    #[tokio::test]
    async fn snapshot_rechecks_registration_and_never_delivers_a_frame() {
        let (host, desktop) = test_host().await;
        let control = host.control();
        let ExternalReply::Registered(mut caps) = control
            .request(ExternalRequest::RegisterClient)
            .await
            .unwrap()
        else {
            panic!()
        };
        let client = caps.client_scope;
        let provider = Arc::new(Provider::default());
        let state = Observations::default();
        *state.provider.lock().unwrap() = Some(SessionProvider {
            session_id: control.status().await.unwrap().session_id,
            coordinator: Some(Arc::new(SemanticCoordinator::new(provider.clone()))),
        });
        state.negotiate(control, &mut caps).await;
        assert!(caps.operations.semantic_only);
        provider.finish.notify_one();
        let value = serde_json::to_value(state.semantic(control, client).await.unwrap()).unwrap();
        assert_eq!(value["semantic"]["sampled_mono_us"], "42");
        for key in ["clock_origin", "excluded_apps", "observation_id", "image"] {
            assert!(!value.to_string().contains(key));
        }
        provider.started.notified().await;
        let (reply, ()) = tokio::join!(state.semantic(control, client), async {
            provider.started.notified().await;
            control
                .request(ExternalRequest::RetireClient { client })
                .await
                .unwrap();
            provider.finish.notify_one();
        });
        assert!(reply.is_err());
        assert!(desktop.observations().is_empty());
        assert_eq!(host.jpeg_encodes(), 0);
        control.stop().await.unwrap();
    }
}
