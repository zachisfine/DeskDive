//! Public checks send no credentials. Only --auth opens authenticated realtime sessions.
use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

#[cfg(target_os = "linux")]
use deskdive::desktop::DesktopBackend;
use deskdive::{
    config::{AppConfig, CredentialsStore, EnvFileStore},
    desktop::CaptureRequest,
    i18n::{I18nCatalog, Locale, MsgKey, MsgKey::*},
    models::ModelError,
    overlay::{self, PillState, Scene},
    recording::{self, RecordingErrorCode},
};
use futures::{FutureExt, StreamExt};
use serde::Serialize;
use tokio::{process::Command, time::timeout};
use url::Url;

/// Only the original English text is part of the diagnostics wire format.
#[derive(Serialize)]
#[serde(transparent)]
struct CheckText {
    english: String,
    #[serde(skip)]
    key: Option<MsgKey>,
    #[serde(skip)]
    arg: Option<CheckArg>,
}

enum CheckArg {
    Slot(&'static str, String),
    Context(String),
}

impl CheckText {
    fn translated(english: impl Into<String>, key: MsgKey) -> Self {
        Self {
            english: english.into(),
            key: Some(key),
            arg: None,
        }
    }

    fn availability(english: impl Into<String>, ok: bool) -> Self {
        Self::translated(
            english,
            if ok {
                DoctorDetailAvailable
            } else {
                DoctorDetailUnavailable
            },
        )
    }

    fn with_arg(mut self, slot: &'static str, value: impl ToString) -> Self {
        self.arg = Some(CheckArg::Slot(slot, value.to_string()));
        self
    }

    fn with_context(mut self, value: impl Into<String>) -> Self {
        self.arg = Some(CheckArg::Context(value.into()));
        self
    }

    fn render(&self, catalog: I18nCatalog) -> String {
        let Some(key) = self.key else {
            return self.english.clone();
        };
        let text = catalog.text(key);
        match &self.arg {
            Some(CheckArg::Slot(slot, value)) => text.replace(slot, value),
            Some(CheckArg::Context(value)) => format!("{text} ({value})"),
            None if catalog.locale == Locale::En && key != DoctorCheckRealtimeAuth => {
                self.english.clone()
            }
            None => text.to_owned(),
        }
    }
}

impl From<MsgKey> for CheckText {
    fn from(key: MsgKey) -> Self {
        Self::translated(I18nCatalog::new(Locale::En).text(key), key)
    }
}

impl From<String> for CheckText {
    fn from(english: String) -> Self {
        Self {
            english,
            key: None,
            arg: None,
        }
    }
}

impl From<&str> for CheckText {
    fn from(english: &str) -> Self {
        Self::from(english.to_owned())
    }
}

#[derive(Serialize)]
struct Check {
    name: CheckText,
    ok: bool,
    detail: CheckText,
    fix: Option<String>,
}

#[derive(Default)]
pub(crate) struct Report(Vec<Check>);

impl Report {
    fn check(
        &mut self,
        name: impl Into<CheckText>,
        ok: bool,
        detail: impl Into<CheckText>,
        fix: impl Into<String>,
    ) {
        self.0.push(Check {
            name: name.into(),
            ok,
            detail: detail.into(),
            fix: (!ok).then(|| fix.into()),
        });
    }

    fn print(&self, json: bool, locale: Locale) -> io::Result<()> {
        let mut out = io::stdout().lock();
        if json {
            let mut next = Vec::new();
            for fix in self.0.iter().filter_map(|c| c.fix.as_deref()) {
                if !next.contains(&fix) {
                    next.push(fix);
                }
            }
            let status = if next.is_empty() { "ok" } else { "issues" };
            if next.is_empty() {
                next.push("deskdive run --text-only");
            }
            serde_json::to_writer(
                &mut out,
                &serde_json::json!({
                    "status":status, "checks":self.0, "next_steps":next
                }),
            )?;
            return writeln!(out);
        }
        let catalog = I18nCatalog::new(locale);
        writeln!(out, "{}", catalog.text(DoctorTitle))?;
        for check in &self.0 {
            let status = catalog.text(if check.ok {
                DoctorStatusOk
            } else {
                DoctorStatusMissing
            });
            writeln!(
                out,
                "[{status}] {} {}",
                check.name.render(catalog),
                check.detail.render(catalog)
            )?;
            if let Some(fix) = &check.fix {
                writeln!(
                    out,
                    "  {}",
                    catalog.text(DoctorFixPrefix).replace("{fix}", fix)
                )?;
            }
        }
        Ok(())
    }
}

async fn executable(command: &mut Command) -> bool {
    let probe = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(timeout(Duration::from_secs(3), probe).await, Ok(Ok(status)) if status.success())
}

fn worker_python(directory: &str, windows: bool) -> PathBuf {
    // Installed binaries must never probe paths on the build machine.
    if windows {
        // cmd treats a forward slash in the executable name as a switch.
        let base = directory.trim_end_matches(['/', '\\']).replace('/', "\\");
        if base.is_empty() {
            PathBuf::from(r"Scripts\python.exe")
        } else {
            PathBuf::from(format!(r"{base}\Scripts\python.exe"))
        }
    } else {
        Path::new(directory).join("bin/python")
    }
}

async fn worker(report: &mut Report, name: &str, minor: u8, modules: &str) {
    let directory = format!("engine/{name}/.venv");
    let python = worker_python(&directory, cfg!(windows));
    // Do not import CUDA or load weights in the diagnostic process.
    let check = format!(
        "import sys, importlib.util as u; sys.exit(0 if sys.version_info[:2] == (3,{minor}) and all(u.find_spec(m) for m in '{modules}'.split()) else 1)"
    );
    let ok = executable(Command::new(&python).args(["-I", "-c", &check])).await;
    let install = format!(
        "{} -m pip install -r engine/{name}/requirements.txt",
        python.display()
    );
    let fix = if python.exists() {
        install
    } else if cfg!(windows) {
        // Let cmd handle && even when pasted into Windows PowerShell 5.1.
        format!(r#"cmd.exe /d /c "py -3.{minor} -m venv {directory} && {install}""#)
    } else {
        format!("python3.{minor} -m venv {directory} && {install}")
    };
    report.check(
        directory,
        ok,
        CheckText::availability(format!("(optional Python 3.{minor} worker)"), ok)
            .with_context(format!("Python 3.{minor}")),
        fix,
    );
}

#[cfg(target_os = "linux")]
const DISPLAY_FIX: &str = "xvfb-run -a deskdive doctor";
#[cfg(not(target_os = "linux"))]
const DISPLAY_FIX: &str = "deskdive run --headless --text-only";

#[cfg(target_os = "linux")]
fn extensions(report: &mut Report) {
    use x11rb::protocol::xproto::ConnectionExt;
    let Ok((conn, _)) = x11rb::connect(None) else {
        return;
    };
    for name in [
        "RANDR",
        "MIT-SHM",
        "XTEST",
        "XInputExtension",
        "SHAPE",
        "RENDER",
        "XFIXES",
        "Composite",
        "XKEYBOARD",
    ] {
        let available = conn
            .query_extension(name.as_bytes())
            .is_ok_and(|reply| reply.reply().is_ok_and(|r| r.present));
        report.check(
            format!("X11 {name}"),
            available,
            if available {
                CheckText::from(DoctorDetailAvailable)
            } else {
                CheckText::translated("unavailable on this server", DoctorDetailUnavailable)
            },
            DISPLAY_FIX,
        );
    }
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
fn remote_desktop(report: &mut Report, types: Option<u32>) {
    let Some(mask) = types else {
        report.check(
            DoctorCheckRemoteDesktop,
            false,
            DoctorDetailUnavailable,
            "busctl --user get-property org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop org.freedesktop.portal.RemoteDesktop AvailableDeviceTypes",
        );
        return;
    };
    let mut devices = Vec::new();
    for (bit, name) in [(1, "KEYBOARD"), (2, "POINTER"), (4, "TOUCHSCREEN")] {
        if mask & bit != 0 {
            devices.push(name.to_owned());
        }
    }
    // Preserve a reported zero and any bits this version does not recognize.
    if mask == 0 || mask & !7 != 0 {
        devices.push(format!("{:#x}", mask & !7));
    }
    let devices = devices.join(", ");
    report.check(
        DoctorCheckRemoteDesktop,
        true,
        CheckText::translated(
            format!("advertised devices: {devices} (passive query only)"),
            DoctorDetailDeviceTypes,
        )
        .with_arg("{devices}", devices),
        "",
    );
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
fn wayland_input_monitor(
    report: &mut Report,
    enabled: bool,
    probe: impl FnOnce() -> io::Result<usize>,
) {
    if !enabled {
        report.check(
            "Wayland input monitor",
            true,
            "disabled (opt-in via [control] wayland_monitor = true)",
            "",
        );
        return;
    }
    match probe() {
        Ok(count) => {
            let noun = if count == 1 { "device" } else { "devices" };
            report.check(
                "Wayland input monitor",
                true,
                format!("{count} readable evdev {noun} (verified Escape key, read-only probe)"),
                "",
            );
        }
        Err(err) => {
            let fix = if err.kind() == io::ErrorKind::PermissionDenied {
                "grant read access to /dev/input/event* (for example, add your user to the input group or configure a local udev ACL) for [control] wayland_monitor = true"
            } else {
                "attach a physical keyboard readable under /dev/input/event* or set [control] wayland_monitor = false"
            };
            report.check(
                "Wayland input monitor",
                false,
                format!("Wayland evdev: {err}"),
                fix,
            );
        }
    }
}

/// Probe the overlay independently, even if capture needs additional tools.
#[cfg(target_os = "linux")]
async fn wayland_display(
    report: &mut Report,
    request: CaptureRequest,
    exclusions: &[String],
    _wayland_monitor: bool,
) -> Result<(), super::Error> {
    use deskdive::session::Session;
    report.check(
        DoctorCheckInputInjection,
        false,
        CheckText::translated(
            "native Wayland is capture-only. Guide cannot click or type",
            DoctorDetailUnavailable,
        ),
        "use --session x11 to drive XWayland windows only",
    );
    #[cfg(feature = "wayland")]
    {
        use deskdive::desktop::wayland::CaptureTool;
        remote_desktop(
            report,
            deskdive::diagnostics::remote_desktop_device_types().await,
        );
        wayland_input_monitor(
            report,
            _wayland_monitor,
            deskdive::desktop::wayland::probe_evdev_monitor,
        );
        let shell = deskdive::desktop::wayland::has_layer_shell();
        let detail = match shell {
            Some(true) => {
                "zwlr_layer_shell_v1 available for a transparent, click-through Guide overlay"
            }
            Some(false) => {
                "no zwlr_layer_shell_v1 — capture + terminal/MCP mode only (typical on stock GNOME)"
            }
            None => "could not verify zwlr_layer_shell_v1 on the current compositor",
        };
        report.check(
            "Wayland overlay",
            shell == Some(true),
            detail,
            "use Guide/DryRun preview in the terminal or X11/wlroots for an on-screen overlay",
        );
        // Both paths can open a ScreenCast chooser, including KWin's fallback.
        // Only check prerequisites here, without constructing a capture session.
        let prerequisite = match CaptureTool::detect() {
            CaptureTool::Portal => Some((
                "gst-inspect-1.0",
                "pipewiresrc",
                "Check the GStreamer PipeWire plugin",
            )),
            CaptureTool::KWin => {
                let registration = deskdive::desktop::kwin::inspect_current();
                report.check(
                    "KWin desktop entry",
                    registration.ok,
                    registration.detail,
                    registration.fix.unwrap_or_default(),
                );
                if registration.ok {
                    return Ok(());
                }
                Some(("spectacle", "--version", "deskdive register"))
            }
            _ => None,
        };
        if let Some((program, arg, fix)) = prerequisite {
            let present = executable(Command::new(program).arg(arg)).await;
            report.check(
                CheckText::translated("Wayland capture", CheckCapture)
                    .with_context(format!("{program} {arg}")),
                present,
                CheckText::availability(format!("{program} {arg} (capture not tested)"), present),
                fix,
            );
            return Ok(());
        }
    }
    let fix = "check that grim is installed and the compositor supports screen capture";

    let desktop = match deskdive::desktop::desktop_for(Session::Wayland) {
        Ok(desktop) => desktop,
        Err(e) => {
            report.check("Wayland capture", false, e.to_string(), fix);
            return Ok(());
        }
    };
    desktop.configure_exclusions(exclusions)?;
    let obs = match desktop.observe(request).await {
        Ok(obs) => obs,
        Err(e) => {
            report.check("Wayland capture", false, e.to_string(), fix);
            return Ok(());
        }
    };
    let via = desktop.capture_backend().unwrap_or("Wayland capture");
    report.check("Wayland capture", true, format!("via {via}"), "");
    #[cfg(feature = "wayland")]
    if let Some(hint) =
        deskdive::desktop::wayland::WaylandDesktop::blank_capture_diagnostic(&obs.frame)
    {
        report.check(
            "Wayland image",
            false,
            "the captured frame is entirely black",
            hint,
        );
    }
    for m in &obs.monitors {
        let b = m.bounds;
        report.check(
            CheckText::translated(format!("Monitor {}", m.id), DoctorCheckMonitor)
                .with_arg("{id}", &m.id),
            true,
            format!(
                "{}x{} at ({}, {}) · {:.2}x{}",
                b.width,
                b.height,
                b.x,
                b.y,
                m.scale_factor,
                if m.primary { " primary" } else { "" }
            ),
            "",
        );
    }
    Ok(())
}

async fn display(
    report: &mut Report,
    hud: overlay::HudOptions,
    request: CaptureRequest,
    exclusions: &[String],
    _wayland_monitor: bool,
) -> Result<(), super::Error> {
    #[cfg(target_os = "linux")]
    let (desktop, xwayland) = {
        use deskdive::session::{self, Outcome, Session};
        let xwayland = match session::resolve() {
            Outcome::Headless => {
                report.check(
                    CheckText::translated("DISPLAY", DoctorCheckDisplay).with_context("DISPLAY"),
                    false,
                    CheckText::translated(
                        "unset. Use a graphical session for desktop control.",
                        DoctorDetailMissing,
                    ),
                    DISPLAY_FIX,
                );
                return Ok(());
            }
            Outcome::Unreachable { reason } => {
                report.check(DoctorCheckDisplay, false, reason, DISPLAY_FIX);
                return Ok(());
            }
            Outcome::NeedsChoice { reason, .. } => {
                report.check(
                    DoctorCheckDisplay,
                    false,
                    reason,
                    "deskdive doctor --session wayland (or --session x11)",
                );
                return Ok(());
            }
            Outcome::Unsupported {
                session,
                how,
                reason,
            } => {
                report.check(DoctorCheckDisplay, true, format!("{session}, {how}"), "");
                report.check(
                    format!("{session} support"),
                    false,
                    reason,
                    "cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive",
                );
                return Ok(());
            }
            Outcome::Ready {
                session,
                how,
                control,
            } => {
                report.check(DoctorCheckDisplay, true, format!("{session}, {how}"), "");
                if let Some(note) = control.note {
                    report.check(DoctorCheckDisplayControl, true, note, "");
                }
                if control.backend == Session::Wayland {
                    return wayland_display(report, request, exclusions, _wayland_monitor).await;
                }
                session == Session::Wayland && control.backend == Session::X11
            }
        };
        let display = std::env::var("DISPLAY").unwrap_or_default();
        if display.is_empty() {
            report.check(
                "DISPLAY",
                false,
                CheckText::translated(
                    "unset. Use an X11 session for desktop control.",
                    DoctorDetailMissing,
                ),
                DISPLAY_FIX,
            );
            return Ok(());
        }
        let desktop = deskdive::desktop::X11Desktop::new()?;
        report.check("DISPLAY", true, display, "");
        extensions(report);
        (desktop, xwayland)
    };
    #[cfg(not(target_os = "linux"))]
    let (desktop, xwayland) = (deskdive::desktop::platform_desktop()?, false);
    desktop.configure_exclusions(exclusions)?;
    let caps = desktop.capabilities();
    let monitoring = caps.physical_input_monitoring
        && !matches!(
            desktop.events().next().now_or_never(),
            Some(None | Some(Err(_)))
        );
    report.check(
        if cfg!(target_os = "linux") {
            CheckText::translated("XI2 physical input monitoring", DoctorCheckInputMonitor)
                .with_context("XI2")
        } else {
            CheckText::from(DoctorCheckInputMonitor)
        },
        monitoring,
        if monitoring {
            DoctorDetailActive
        } else {
            DoctorDetailUnavailable
        },
        DISPLAY_FIX,
    );
    report.check(
        DoctorCheckInputInjection,
        caps.input_injection,
        if caps.input_injection {
            if xwayland {
                CheckText::from("available for XWayland windows only")
            } else {
                CheckText::from(DoctorDetailAvailable)
            }
        } else {
            CheckText::from(DoctorDetailUnavailable)
        },
        if xwayland {
            "deskdive doctor --session wayland (or sign in on Xorg)"
        } else {
            DISPLAY_FIX
        },
    );
    let obs = desktop.observe(request.clone()).await?;
    for m in &obs.monitors {
        let b = m.bounds;
        report.check(
            CheckText::translated(format!("Monitor {}", m.id), DoctorCheckMonitor)
                .with_arg("{id}", &m.id),
            true,
            format!(
                "{}x{} at ({}, {}) · {:.1} DPI ({:.2}x){}",
                b.width,
                b.height,
                b.x,
                b.y,
                m.scale_factor * 96.,
                m.scale_factor,
                if m.primary { " primary" } else { "" }
            ),
            "",
        );
    }
    let overlay = overlay::platform_overlay_with_options(hud)?;
    overlay
        .present_hud(
            Scene {
                revision: 0,
                bounds: obs.bounds,
                shapes: vec![],
                pill: PillState::Ready,
            },
            Default::default(),
        )
        .await?;
    overlay.hide_for_capture().await?;
    let requested = overlay.hud_diagnostics().map(|(_, strategy)| strategy);
    let capture = desktop.observe(request).await;
    overlay.restore_after_capture().await?;
    // The guarded read may have retired a failed MIT-SHM segment.
    #[cfg(target_os = "linux")]
    report.check(
        "X11 capture",
        true,
        if desktop.uses_shm() {
            "via MIT-SHM"
        } else {
            "via GetImage"
        },
        "",
    );
    let clean = capture?;
    let diag = overlay.hud_diagnostics();
    let mode = if let Some((scale, strategy)) = diag {
        report.check(DoctorCheckHudScale, true, format!("{scale:.2}x"), "");
        if requested == Some(overlay::CaptureStrategy::Reconstruct)
            && strategy == overlay::CaptureStrategy::Hide
        {
            "Reconstruct used the Hide fallback for this cycle check".to_owned()
        } else if strategy == overlay::CaptureStrategy::Hide && !caps.capture_exclusion {
            "Hide fallback capture cycle check (HUD hidden during capture)".to_owned()
        } else {
            format!("{strategy:?} capture cycle check")
        }
    } else {
        "No native HUD".to_owned()
    };
    let exclusion_ok = clean.bounds == obs.bounds
        && !clean.frame.is_empty()
        && (caps.capture_exclusion
            || matches!(
                diag,
                Some((
                    _,
                    overlay::CaptureStrategy::Native
                        | overlay::CaptureStrategy::Hide
                        | overlay::CaptureStrategy::Reconstruct
                ))
            ));
    report.check(DoctorCheckCaptureExclusion, exclusion_ok, mode, DISPLAY_FIX);
    Ok(())
}

fn key_fix(key: &str) -> String {
    if cfg!(windows) {
        format!(
            "$env:{key} = [System.Net.NetworkCredential]::new('', (Read-Host '{key}' -AsSecureString)).Password"
        )
    } else {
        format!("read -rs -p '{key} ' {key} && export {key}")
    }
}

use deskdive::diagnostics::PROBE_TIMEOUT;
pub use deskdive::diagnostics::{ProbeFailure, probe};

fn probe_detail(error: &ProbeFailure) -> CheckText {
    let key = match error {
        ProbeFailure::Endpoint => ModelsInvalidEndpoint,
        ProbeFailure::Dns => ProbeDns,
        ProbeFailure::Tcp => ProbeTcp,
        ProbeFailure::Tls => ProbeTls,
        ProbeFailure::Http => ProbeHttp,
        ProbeFailure::WebSocket => ProbeWebSocket,
        ProbeFailure::Status(status) | ProbeFailure::WebSocketStatus(status) => {
            return CheckText::translated(error.to_string(), ProbeStatus)
                .with_arg("{status}", status);
        }
    };
    CheckText::translated(error.to_string(), key)
}

fn local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn selected_providers(
    config: &AppConfig,
    all_routes: bool,
) -> Result<Vec<(&str, deskdive::config::ProviderConfig)>, ModelError> {
    let mut selected = Vec::new();
    for (role, route) in config.routing.iter() {
        if let Some(provider) = config.active_provider(role, route)? {
            let resolved = (route.provider(), provider);
            if !selected.contains(&resolved) {
                selected.push(resolved);
            }
        }
    }
    if all_routes {
        for (name, provider) in &config.providers {
            if !selected.iter().any(|(active, _)| active == name) {
                selected.push((name, provider.clone()));
            }
        }
    }
    Ok(selected)
}

pub(crate) async fn models(
    report: &mut Report,
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
) -> Result<(), ModelError> {
    let selected = selected_providers(config, all_routes)?;
    let audio = all_routes || config.routing.speech.provider() != "disabled";
    let mut endpoints = BTreeSet::new();
    let mut dexter = false;
    let mut vlx = false;
    for (_, provider) in &selected {
        let profile = provider.profile();
        let key = profile.credential_env();
        let fix = key
            .map(key_fix)
            .unwrap_or_else(|| "Check provider credentials".into());
        let label = provider
            .credential_name
            .as_deref()
            .or(key)
            .map(CheckText::from)
            .unwrap_or_else(|| DoctorCheckCredentials.into());
        match store.resolve(provider) {
            Ok((Some(_), _)) => report.check(label, true, DoctorDetailPresent, ""),
            Ok((None, _)) => {}
            Err(ModelError::MissingEnv { .. }) => {
                report.check(label, false, DoctorDetailMissing, fix)
            }
            Err(_) => report.check(
                label,
                false,
                CheckText::translated("credentials file unavailable", DoctorDetailUnavailable),
                "Check credentials file ownership and permissions",
            ),
        }
        if matches!(
            profile.adapter.as_str(),
            "disabled" | "os" | "direct" | "passthrough"
        ) {
            continue;
        }
        let Ok(url) = profile.probe_url() else {
            report.check(
                DoctorCheckEndpoint,
                false,
                DoctorDetailMissing,
                "Configure the provider endpoint",
            );
            continue;
        };
        if local(&url) {
            dexter |= profile.adapter == "vla-msgpack";
            vlx |= matches!(provider.kind.as_str(), "vlx" | "os_then_vlx");
        }
        // Public probes intentionally exclude model query parameters.
        let mut url = url;
        url.set_query(None);
        endpoints.insert(url);
    }
    #[cfg(target_os = "linux")]
    if audio {
        for program in ["arecord", "aplay"] {
            report.check(
                program,
                executable(Command::new(program).arg("--version")).await,
                "voice audio tool",
                "sudo apt-get install alsa-utils",
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = audio;
    if dexter {
        worker(
            report,
            "dexter",
            13,
            "torch transformers lerobot dexter_server vla_protocol msgpack websockets PIL",
        )
        .await;
    }
    if vlx {
        worker(
            report,
            "vlx",
            12,
            "torch transformers fla fastapi uvicorn PIL",
        )
        .await;
    }
    if dexter || vlx {
        let ok = executable(Command::new("nvidia-smi").arg("-L")).await;
        report.check(
            "nvidia-smi",
            ok,
            CheckText::availability("CUDA workers", ok).with_context("CUDA"),
            "Check local worker GPU drivers",
        );
    }
    let probes = endpoints.into_iter().map(|url| async move {
        let result = probe(&url).await;
        (url.origin().ascii_serialization(), result)
    });
    for (origin, result) in futures::future::join_all(probes).await {
        match result {
            Ok(()) => report.check(origin, true, DoctorDetailConnected, ""),
            Err(error) => report.check(
                origin,
                false,
                probe_detail(&error),
                match error {
                    ProbeFailure::Status(401 | 403) | ProbeFailure::WebSocketStatus(401 | 403) => {
                        "Check provider authentication"
                    }
                    _ => "Check the configured provider endpoint and network",
                },
            ),
        }
    }
    Ok(())
}

fn desktop_error_fix(message: &str) -> &'static str {
    if message.contains("GNOME XWayland") || message.contains("--session wayland") {
        "deskdive doctor --session wayland (or sign in on Xorg with --session x11)"
    } else {
        DISPLAY_FIX
    }
}

pub async fn run_with_options(
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), super::Error> {
    config.validate()?;
    let locale = hud.locale;
    let mut report = Report::default();
    let request = CaptureRequest {
        monitor_id: config.control.monitor_id.clone(),
        ..Default::default()
    };
    if let Err(e) = display(
        &mut report,
        hud,
        request,
        &config.privacy.excluded_apps,
        config.control.wayland_monitor,
    )
    .await
    {
        let message = e.to_string();
        let fix = desktop_error_fix(&message);
        report.check(DoctorCheckDesktop, false, message, fix);
    }
    models(&mut report, config, store, all_routes).await?;
    // Recording is optional. Its availability never changes the route verdict.
    let detail = match recording::platform_backend().probe(&config.recording) {
        Ok(encoder) => CheckText::translated(&encoder, DoctorDetailAvailable).with_context(encoder),
        Err(error) => match error.code {
            RecordingErrorCode::NoFfmpeg => RecNoFfmpeg.into(),
            RecordingErrorCode::CleanUnsupported => RecCleanUnsupported.into(),
            RecordingErrorCode::PermissionDenied => TuiPermissionDenied.into(),
            _ => CheckText::translated(error.detail, DoctorDetailUnavailable),
        },
    };
    report.check(DoctorCheckRecording, true, detail, "");
    report.print(json, locale)?;
    Ok(())
}

pub async fn run(
    config: &AppConfig,
    all_routes: bool,
    auth: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), super::Error> {
    let path = deskdive::config::default_config_dir()
        .ok_or("Home directory unavailable")?
        .join("env");
    let all_routes =
        all_routes || std::env::var("DESKDIVE_DOCTOR_ALL_ROUTES").as_deref() == Ok("1");
    let store = EnvFileStore::new(path);
    if auth {
        let selected = selected_providers(config, all_routes)?;
        let mut report = Report::default();
        for (name, provider) in selected {
            if !matches!(
                provider.profile().adapter.as_str(),
                "gemini-live" | "qwen-omni-realtime" | "openai-realtime"
            ) {
                continue;
            }
            let ok = timeout(
                PROBE_TIMEOUT,
                deskdive::models::routing::authenticate_realtime(&provider, &store),
            )
            .await
            .unwrap_or(false);
            report.check(
                CheckText::translated("realtime_auth", DoctorCheckRealtimeAuth),
                ok,
                if ok {
                    CheckText::translated(format!("{name} authenticated"), CheckPassed)
                        .with_context(name)
                } else {
                    CheckText::translated(format!("{name} handshake failed"), CheckAuthFailed)
                        .with_arg("{name}", name)
                },
                "Check the realtime model, endpoint and API key",
            );
        }
        if report.0.is_empty() {
            report.check(
                CheckText::translated("realtime_auth", DoctorCheckRealtimeAuth),
                false,
                CheckText::translated("No realtime route selected", DoctorDetailMissing),
                "Select a realtime provider",
            );
        }
        report.print(json, hud.locale)?;
        return Ok(());
    }
    run_with_options(config, &store, all_routes, json, hud).await
}

#[cfg(test)]
mod tests {
    use super::{DISPLAY_FIX, Path, Url, desktop_error_fix, local, worker_python};

    #[test]
    fn worker_python_uses_windows_scripts_and_unix_bin() {
        let directory = "engine/dexter/.venv";
        assert_eq!(
            worker_python(directory, true),
            Path::new(r"engine\dexter\.venv\Scripts\python.exe")
        );
        assert_eq!(
            worker_python(directory, false),
            Path::new("engine/dexter/.venv/bin/python")
        );
    }

    #[tokio::test]
    async fn missing_worker_only_installs_after_venv_creation() {
        let mut report = super::Report::default();
        super::worker(&mut report, "missing-worker", 13, "torch").await;
        let fix = report.0[0].fix.as_deref().unwrap();
        let expected = if cfg!(windows) {
            "cmd.exe /d /c \"py -3.13 -m venv engine/missing-worker/.venv && \
             engine\\missing-worker\\.venv\\Scripts\\python.exe -m pip install -r engine/missing-worker/requirements.txt\""
        } else {
            "python3.13 -m venv engine/missing-worker/.venv && \
             engine/missing-worker/.venv/bin/python -m pip install -r engine/missing-worker/requirements.txt"
        };
        assert_eq!(fix, expected);
    }

    #[test]
    fn only_loopback_endpoints_can_require_local_workers() {
        for (endpoint, expected) in [
            ("ws://localhost:8765/ws", true),
            ("http://127.0.0.1:8000", true),
            ("http://[::1]:8000", true),
            ("wss://dexter.example.org/ws", false),
            ("http://192.168.1.2:8000", false),
        ] {
            assert_eq!(
                local(&Url::parse(endpoint).unwrap()),
                expected,
                "{endpoint}"
            );
        }
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    #[test]
    fn remote_desktop_distinguishes_zero_unknown_bits_and_unavailable_metadata() {
        use super::{I18nCatalog, Locale, Report, remote_desktop};

        let catalog = I18nCatalog::new(Locale::ZhCn);
        for (types, english, localized) in [
            (
                Some(0),
                "advertised devices: 0x0 (passive query only)",
                "报告的设备类型 0x0（仅只读查询）",
            ),
            (
                Some(12),
                "advertised devices: TOUCHSCREEN, 0x8 (passive query only)",
                "报告的设备类型 TOUCHSCREEN, 0x8（仅只读查询）",
            ),
            (None, "unavailable", "不可用"),
        ] {
            let mut report = Report::default();
            remote_desktop(&mut report, types);
            let [check] = report.0.as_slice() else {
                panic!("expected one metadata check")
            };
            assert_eq!(check.name.render(catalog), "远程桌面设备查询");
            assert_eq!(check.detail.render(catalog), localized);
            let json = serde_json::to_value(check).unwrap();
            assert_eq!(json["name"], "Remote desktop devices");
            assert_eq!(json["detail"], english);
            assert_eq!(json["ok"], types.is_some());
        }
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    #[test]
    fn wayland_input_monitor_skips_probe_when_disabled_and_reports_readiness() {
        use super::{Report, io, wayland_input_monitor};

        let mut report = Report::default();
        wayland_input_monitor(&mut report, false, || {
            panic!("disabled wayland_monitor must not touch /dev/input")
        });
        let [disabled] = report.0.as_slice() else {
            panic!("expected one check")
        };
        let json = serde_json::to_value(disabled).unwrap();
        assert_eq!(json["name"], "Wayland input monitor");
        assert_eq!(json["ok"], true);
        assert!(
            json["detail"]
                .as_str()
                .unwrap()
                .contains("wayland_monitor = true")
        );
        assert!(json["fix"].is_null());

        for (count, expected_word) in [
            (1, "1 readable evdev device "),
            (8, "8 readable evdev devices "),
        ] {
            let mut report = Report::default();
            wayland_input_monitor(&mut report, true, || Ok(count));
            let json = serde_json::to_value(&report.0[0]).unwrap();
            assert_eq!(json["ok"], true);
            assert!(json["detail"].as_str().unwrap().contains(expected_word));
            assert!(json["fix"].is_null());
        }

        let mut report = Report::default();
        wayland_input_monitor(&mut report, true, || {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        let json = serde_json::to_value(&report.0[0]).unwrap();
        assert_eq!(json["ok"], false);
        assert!(
            json["detail"]
                .as_str()
                .unwrap()
                .starts_with("Wayland evdev:")
        );
        assert!(json["fix"].as_str().unwrap().contains("input group"));

        let mut report = Report::default();
        wayland_input_monitor(&mut report, true, || {
            Err(io::Error::other("no verified evdev Escape key"))
        });
        let json = serde_json::to_value(&report.0[0]).unwrap();
        assert_eq!(json["ok"], false);
        assert!(
            json["detail"]
                .as_str()
                .unwrap()
                .contains("no verified evdev Escape key")
        );
        assert!(
            json["fix"]
                .as_str()
                .unwrap()
                .contains("wayland_monitor = false")
        );
    }

    #[test]
    fn gnome_masked_root_error_avoids_xvfb_suggestion() {
        let masked = desktop_error_fix("GNOME XWayland returned a blank desktop.");
        assert!(!masked.contains("xvfb-run"));
        assert!(masked.contains("--session wayland"));
        assert_eq!(desktop_error_fix("display vanished"), DISPLAY_FIX);
    }
}
