//! Authenticated long-lived streams use the same Owner as short-lived IPC.
use super::DaemonServer;
use crate::{
    desktop::{CheckResult, DesktopBackend, EntryState, Rect, TextEntryEvidence},
    models::FrameView,
    overlay::FrameTapState,
    surface::{
        CapturePriority, ConnectionScope, FramePacer, LocalConnection,
        frame::{FrameFormat, FrameMetadata, FrameSequence, LocalFrame},
        local::{TapStream, write_message},
        tap::{FrameTap, TapEvidence, keeps_indicator_visible},
    },
};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{Instant, timeout},
};

impl DaemonServer {
    pub(crate) fn tap_enabled(&self) -> bool {
        self.0.frame_tap.enabled && self.0.desktop.is_some()
    }

    pub(crate) async fn persistent(
        self,
        scope: ConnectionScope,
        mut stream: impl AsyncRead + AsyncWrite + Unpin + Send,
    ) -> io::Result<()> {
        let connection = self
            .control()
            .connect_local(scope)
            .await
            .map_err(io::Error::other)?;
        let id = connection.binding().connection_id;
        let result = match scope {
            ConnectionScope::Controller => {
                // The registration returned here scopes subsequent ordinary IPC requests.
                match write_message(&mut stream, connection.binding()).await {
                    Ok(()) => connection.watch_controller(stream, self.host()).await,
                    Err(error) => Err(error),
                }
            }
            ConnectionScope::FrameTap => {
                let result = self.share(connection.clone(), stream).await;
                connection.revoke();
                let _ = self.0.overlay.set_frame_tap(FrameTapState::Revoked).await;
                result
            }
            ConnectionScope::Adapter => unreachable!(),
        };
        self.control().disconnect_local(id).await;
        result
    }

    async fn tap_evidence(
        &self,
        desktop: &dyn DesktopBackend,
        source: Rect,
    ) -> io::Result<TapEvidence> {
        let overlay = &self.0.overlay;
        if !matches!(
            timeout(
                crate::subprocess::STATELESS_TIMEOUT,
                desktop.text_entry_evidence()
            )
            .await,
            Ok(Ok(TextEntryEvidence::Clear))
        ) || !desktop.capabilities().capture_exclusion
            || !overlay.is_visible_surface()
            || !overlay
                .hud_diagnostics()
                .is_some_and(keeps_indicator_visible)
            || overlay.active_trusted().is_some()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let coverage = desktop.check_app_exclusion(source, &self.0.privacy.excluded_apps);
        if coverage != CheckResult::Matched {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(TapEvidence::check(
            source,
            CheckResult::Matched,
            EntryState::Clear,
            &self.0.privacy,
            |_, _| coverage,
        ))
    }

    async fn share(
        &self,
        connection: LocalConnection,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send,
    ) -> io::Result<()> {
        let desktop = self
            .0
            .desktop
            .as_deref()
            .ok_or(io::ErrorKind::NotConnected)?;
        let overlay = &self.0.overlay;
        let binding = connection.binding();
        let tap = Arc::new(Mutex::new(FrameTap::new(Default::default())));
        let mut stream = TapStream::new(connection.clone(), stream, tap.clone())?;
        let mut pacer = FramePacer::new(self.0.frame_tap.max_fps);
        let mut request = self.0.capture.clone();
        request.max_size = Some((1920, 1080));
        let mut sequence = 0;
        loop {
            pacer.request(CapturePriority::FrameTap);
            tokio::select! {
                biased;
                _ = connection.cancelled() => return Ok(()),
                _ = tokio::time::sleep_until(pacer.due_at(Instant::now()).unwrap()) => {}
            }
            FramePacer::next_capture(std::slice::from_mut(&mut pacer), Instant::now());
            let capture = async {
                overlay.hide_for_capture().await.map_err(io::Error::other)?;
                if !overlay
                    .hud_diagnostics()
                    .is_some_and(keeps_indicator_visible)
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                desktop
                    .observe_passive(request.clone())
                    .await
                    .map_err(io::Error::other)
            };
            let sample = tokio::select! {
                biased;
                frame = timeout(Duration::from_secs(1),capture) => frame,
                _ = connection.cancelled() => {
                    let _ = overlay.restore_after_capture().await;
                    return Ok(());
                }
            };
            overlay
                .restore_after_capture()
                .await
                .map_err(io::Error::other)?;
            let frame = sample??;
            if frame.observation_id != 0
                || !connection.accepts(binding)
                || desktop.binding().reference != binding.surface
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let bounds = frame.bounds;
            let evidence = self.tap_evidence(desktop, bounds).await?;
            if sequence == 0 {
                {
                    let mut tap = tap.lock().unwrap();
                    tap.enable();
                    tap.subscribe(binding.clone(), evidence)
                        .map_err(io::Error::other)?;
                }
                overlay.bind_frame_tap(connection.clone());
                overlay
                    .set_frame_tap(FrameTapState::Sharing)
                    .await
                    .map_err(io::Error::other)?;
                self.control()
                    .tap_sharing(binding.connection_id)
                    .await
                    .map_err(io::Error::other)?;
            }
            sequence += 1;
            let number = FrameSequence {
                stream_generation: binding.connection_id,
                sequence,
            };
            let (width, height) = frame.frame.dimensions();
            let pixels = tokio::task::spawn_blocking(move || {
                image::DynamicImage::ImageRgba8(Arc::unwrap_or_clone(frame.frame))
                    .into_rgb8()
                    .into_raw()
            })
            .await?;
            let frame = LocalFrame {
                format: FrameFormat::Rgb3,
                payload: pixels.into(),
                metadata: FrameMetadata {
                    binding: binding.surface,
                    frame: number,
                    bounds,
                    width,
                    height,
                    layout_revision: 1,
                    source_revision: sequence,
                    repeat_base: None,
                },
            };
            let evidence = self.tap_evidence(desktop, bounds).await?;
            tap.lock()
                .unwrap()
                .enqueue(frame, FrameView::Clean, evidence)
                .map_err(io::Error::other)?;
            let evidence = self.tap_evidence(desktop, bounds).await?;
            let mut delivery = std::pin::pin!(stream.deliver(evidence));
            loop {
                tokio::select! {
                    biased;
                    _ = connection.cancelled() => return Ok(()),
                    result = &mut delivery => {
                        if let Some(ack) = result? { pacer.feedback(ack); }
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        self.tap_evidence(desktop,bounds).await?;
                    }
                }
            }
        }
    }
}
