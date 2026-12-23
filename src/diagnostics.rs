//! Local pre-onboarding checks have no provider, credential or model dependency.
use crate::{
    desktop::DesktopBackend,
    overlay::{Overlay, OverlayError},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HudSelfCheck {
    pub captured: bool,
    pub hud_visible: bool,
    pub capture_excluded: bool,
    pub monitor_healthy: bool,
}

use crate::{
    config::AppConfig,
    desktop::{CaptureRequest, NormPoint, platform_desktop},
    i18n::{I18nCatalog, MsgKey},
    overlay::{
        CaptureStrategy, HudContext, HudOptions, OverlayShape, PillState, Scene,
        platform_overlay_with_options,
    },
};

pub async fn hud_self_check(
    desktop: &dyn DesktopBackend,
    overlay: &dyn Overlay,
) -> Result<HudSelfCheck, OverlayError> {
    check(
        desktop,
        overlay,
        I18nCatalog::detect(),
        CaptureRequest::default(),
    )
    .await
}

async fn check(
    desktop: &dyn DesktopBackend,
    overlay: &dyn Overlay,
    catalog: I18nCatalog,
    request: CaptureRequest,
) -> Result<HudSelfCheck, OverlayError> {
    let obs = desktop
        .observe(request.clone())
        .await
        .map_err(|e| OverlayError::Backend(e.to_string()))?;
    let to = NormPoint { x: 0.5, y: 0.45 };
    let mut scene = Scene {
        revision: 1,
        bounds: obs.bounds,
        pill: PillState::Ready,
        shapes: vec![
            OverlayShape::Arrow {
                from: NormPoint { x: 0.38, y: 0.58 },
                to,
            },
            OverlayShape::Label {
                at: to,
                text: catalog.text(MsgKey::Ready).into(),
            },
        ],
    };
    use futures::{FutureExt, StreamExt};
    let mut events = desktop.events();
    let monitor_stream_live = !matches!(
        events.next().now_or_never(),
        Some(None) | Some(Some(Err(_)))
    );
    drop(events);
    let shown = overlay
        .present_hud(scene.clone(), HudContext::default())
        .await;
    let mut captured = !obs.frame.is_empty();
    let capture_excluded = if shown.is_ok() {
        let hide_ok = overlay.hide_for_capture().await.is_ok();
        let strategy = overlay.hud_diagnostics().map(|(_, s)| s);
        let excluded = if hide_ok
            && matches!(
                strategy,
                Some(
                    CaptureStrategy::Native | CaptureStrategy::Hide | CaptureStrategy::Reconstruct
                )
            ) {
            if let Ok(post) = desktop.observe(request).await {
                captured &= !post.frame.is_empty();
                !post.frame.is_empty() && post.bounds == obs.bounds
            } else {
                false
            }
        } else {
            false
        };
        let _ = overlay.restore_after_capture().await;
        tokio::time::sleep(std::time::Duration::from_millis(750)).await;
        excluded
    } else {
        false
    };
    scene.shapes.clear();
    scene.revision += 1;
    overlay.present_hud(scene, HudContext::default()).await?;
    shown?;
    Ok(HudSelfCheck {
        captured,
        hud_visible: true,
        capture_excluded,
        monitor_healthy: desktop.capabilities().physical_input_monitoring && monitor_stream_live,
    })
}

#[cfg(target_os = "linux")]
fn unavailable_hud_message(outcome: &crate::session::Outcome) -> &'static str {
    if matches!(
        outcome,
        crate::session::Outcome::Ready { control, .. }
            if control.backend == crate::session::Session::Wayland
    ) {
        "native Wayland overlay requires zwlr_layer_shell_v1 (stock GNOME Wayland runs capture/terminal-only; --session x11 applies only on Xorg or unmasked XWayland windows)"
    } else {
        "native HUD unavailable"
    }
}

pub async fn run_local_self_check(
    config: &AppConfig,
    hud: HudOptions,
) -> Result<HudSelfCheck, Box<dyn std::error::Error + Send + Sync>> {
    let desktop = platform_desktop()?;
    desktop.configure_exclusions(&config.privacy.excluded_apps)?;
    let catalog = I18nCatalog::new(hud.locale);
    let overlay = platform_overlay_with_options(hud)?;
    // The platform factory also serves capture-only sessions with a no-op overlay.
    if !overlay.is_visible_surface() {
        #[cfg(target_os = "linux")]
        return Err(OverlayError::Unavailable(
            unavailable_hud_message(&crate::session::resolve()).into(),
        )
        .into());
        #[cfg(not(target_os = "linux"))]
        return Err(OverlayError::Unavailable("native HUD unavailable".into()).into());
    }
    Ok(check(
        desktop.as_ref(),
        overlay.as_ref(),
        catalog,
        CaptureRequest {
            monitor_id: config.control.monitor_id.clone(),
            ..Default::default()
        },
    )
    .await?)
}

use std::{io, time::Duration};
use tokio::time::timeout;
use url::Url;

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Advertised device types only. A successful read grants no input permissions.
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub async fn remote_desktop_device_types() -> Option<u32> {
    timeout(PROBE_TIMEOUT, async {
        let bus = zbus::Connection::session().await.ok()?;
        let reply = bus
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(
                    "org.freedesktop.portal.RemoteDesktop",
                    "AvailableDeviceTypes",
                ),
            )
            .await
            .ok()?;
        match reply.body().deserialize().ok()? {
            zbus::Variant::U32(mask) => Some(mask),
            _ => None,
        }
    })
    .await
    .ok()
    .flatten()
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProbeFailure {
    #[error("Invalid endpoint")]
    Endpoint,
    #[error("DNS lookup failed")]
    Dns,
    #[error("TCP connection failed")]
    Tcp,
    #[error("TLS handshake failed")]
    Tls,
    #[error("HTTP request failed")]
    Http,
    #[error("HTTP status {0}")]
    Status(u16),
    #[error("WS handshake failed")]
    WebSocket,
    #[error("WS handshake failed (HTTP status {0})")]
    WebSocketStatus(u16),
}

// Resolve once and pin a single address. Neither redirects nor the HTTP client's
// protocol retries may turn a failed attempt into a successful diagnostic.
pub async fn probe(url: &Url) -> Result<(), ProbeFailure> {
    use ProbeFailure::*;
    use tokio::net::{TcpStream, lookup_host};
    use tokio_tungstenite::tungstenite::Error as WsError;
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Endpoint);
    }
    let host = url.host_str().ok_or(Endpoint)?.trim_matches(['[', ']']);
    let port = url.port_or_known_default().ok_or(Endpoint)?;
    let addr = timeout(PROBE_TIMEOUT, lookup_host((host, port)))
        .await
        .map_err(|_| Dns)?
        .map_err(|_| Dns)?
        .next()
        .ok_or(Dns)?;
    if matches!(url.scheme(), "ws" | "wss") {
        let stream = timeout(PROBE_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| Tcp)?
            .map_err(|_| Tcp)?;
        let handshake = tokio_tungstenite::client_async_tls(url.as_str(), stream);
        return match timeout(PROBE_TIMEOUT, handshake).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(WsError::Http(response))) => Err(WebSocketStatus(response.status().as_u16())),
            Ok(Err(WsError::Tls(_))) => Err(Tls),
            Ok(Err(WsError::Io(_))) | Err(_) if url.scheme() == "wss" => Err(Tls),
            _ => Err(WebSocket),
        };
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(host, addr)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(PROBE_TIMEOUT)
        .build()
        .map_err(|_| Http)?;
    let response = client.get(url.clone()).send().await.map_err(|error| {
        if !error.is_connect() {
            return Http;
        }
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            if let Some(io) = cause.downcast_ref::<io::Error>()
                && matches!(
                    io.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::HostUnreachable
                        | io::ErrorKind::AddrNotAvailable
                )
            {
                return Tcp;
            }
            source = cause.source();
        }
        if url.scheme() == "https" { Tls } else { Tcp }
    })?;
    let status = response.status();
    if status.is_success()
        || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
            && response
                .headers()
                .get_all(reqwest::header::ALLOW)
                .iter()
                .any(|v| {
                    v.to_str().is_ok_and(|methods| {
                        methods
                            .split(',')
                            .any(|m| m.trim().eq_ignore_ascii_case("POST"))
                    })
                })
    {
        return Ok(());
    }
    // Holo and VLX expose POST-only inference routes. Check liveness
    // without submitting a synthetic inference or resending credentials.
    if matches!(status.as_u16(), 404 | 405) {
        let sibling = url
            .path_segments()
            .and_then(|segments| {
                let mut segments: Vec<_> = segments.filter(|s| !s.is_empty()).collect();
                segments.pop()?;
                if segments.last().copied() == Some("chat") {
                    segments.pop();
                }
                segments.push("models");
                Some(format!("/{}", segments.join("/")))
            })
            .map(|path| {
                let mut candidate = url.clone();
                candidate.set_path(&path);
                candidate
            });
        let mut health = url.clone();
        health.set_path("/healthz");
        for candidate in sibling
            .into_iter()
            .chain((health != *url).then_some(health))
            .filter(|candidate| candidate != url)
        {
            if client
                .get(candidate)
                .send()
                .await
                .map_err(|_| Http)?
                .status()
                .is_success()
            {
                return Ok(());
            }
        }
    }
    Err(Status(status.as_u16()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::FakeDesktop,
        overlay::{Overlay, OverlayEvent, PresentationSlot},
    };
    use futures::{future::BoxFuture, stream::BoxStream};

    struct StubOverlay {
        slot: PresentationSlot,
        strategy: Option<CaptureStrategy>,
        hide_ok: bool,
    }

    impl StubOverlay {
        fn new(strategy: Option<CaptureStrategy>, hide_ok: bool) -> Self {
            Self {
                slot: PresentationSlot::default(),
                strategy,
                hide_ok,
            }
        }
    }

    impl Overlay for StubOverlay {
        fn presentation_slot(&self) -> &PresentationSlot {
            &self.slot
        }

        fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
            self.strategy.map(|strategy| (1.0, strategy))
        }

        fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }

        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            Box::pin(futures::stream::pending())
        }

        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            let hide_ok = self.hide_ok;
            Box::pin(async move {
                if hide_ok {
                    Ok(())
                } else {
                    Err(OverlayError::Backend("hide failed".into()))
                }
            })
        }

        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn self_check_acknowledges_verified_hide_fallback_and_rejects_failed_hide_or_missing_diag()
     {
        let desktop = FakeDesktop::new();

        let hide_ok = hud_self_check(
            &desktop,
            &StubOverlay::new(Some(CaptureStrategy::Hide), true),
        )
        .await
        .unwrap();
        assert!(hide_ok.captured && hide_ok.hud_visible && hide_ok.capture_excluded);

        let native_ok = hud_self_check(
            &desktop,
            &StubOverlay::new(Some(CaptureStrategy::Native), true),
        )
        .await
        .unwrap();
        assert!(native_ok.captured && native_ok.hud_visible && native_ok.capture_excluded);

        let hide_failed = hud_self_check(
            &desktop,
            &StubOverlay::new(Some(CaptureStrategy::Hide), false),
        )
        .await
        .unwrap();
        assert!(!hide_failed.capture_excluded);

        let missing_diag = hud_self_check(&desktop, &StubOverlay::new(None, true))
            .await
            .unwrap();
        assert!(!missing_diag.capture_excluded);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_unavailable_message_qualifies_x11_fallback() {
        use crate::session::{Control, How, Outcome, Session};
        let outcome = Outcome::Ready {
            session: Session::Wayland,
            how: How::Requested("--session"),
            control: Control {
                backend: Session::Wayland,
                note: None,
            },
        };
        let msg = unavailable_hud_message(&outcome);
        assert!(msg.contains("zwlr_layer_shell_v1"));
        assert!(msg.contains("unmasked XWayland"));
    }
}
