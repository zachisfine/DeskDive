//! A truthful test sharing indicator, with no native presentation or input.
use deskdive::{
    overlay::{
        CaptureStrategy, FrameTapState, Overlay, OverlayError, OverlayEvent, PresentationSlot,
        Scene,
    },
    surface::{ConnectionScope, local::LocalListener},
};
use futures::{
    StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use std::{path::Path, sync::Mutex};
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Default)]
pub struct TapHud {
    pub state: Mutex<FrameTapState>,
    slot: PresentationSlot,
}
impl Overlay for TapHud {
    fn presentation_slot(&self) -> &PresentationSlot {
        &self.slot
    }
    fn is_visible_surface(&self) -> bool {
        true
    }
    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        Some((1., CaptureStrategy::Native))
    }
    fn set_frame_tap(&self, state: FrameTapState) -> BoxFuture<'_, Result<(), OverlayError>> {
        *self.state.lock().unwrap() = state;
        Box::pin(async { Ok(()) })
    }
    fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        stream::pending().boxed()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
}

pub async fn connect(
    base: &Path,
    scope: ConnectionScope,
) -> impl AsyncRead + AsyncWrite + Unpin + Send + use<> {
    let endpoint = LocalListener::endpoint(base, scope);
    #[cfg(unix)]
    return tokio::net::UnixStream::connect(endpoint).await.unwrap();
    #[cfg(windows)]
    return tokio::net::windows::named_pipe::ClientOptions::new()
        .open(endpoint)
        .unwrap();
}
