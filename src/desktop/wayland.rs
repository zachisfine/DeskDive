//! Optional, capture-only Wayland path. Compositors differ in how they expose
//! screenshots: wlroots compositors work with `grim`, while KDE Plasma's KWin
//! serves native screenshots over `org.kde.KWin.ScreenShot2`. GNOME uses a
//! session-scoped ScreenCast portal stream, also available as a KDE fallback.
//! No global input capabilities are assumed in a Wayland session.

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use zbus::{Fd, OwnedVariant, Variant};

use super::kwin::{self, LogicalOutput};
use super::*;

mod hyprland;
mod physical;

#[derive(Clone, Debug, PartialEq)]
struct WaylandMonitor {
    info: MonitorInfo,
    /// Logical output rectangle from xdg-output, in the compositor's global
    /// logical layout. Used to map a uniform Spectacle fallback capture onto
    /// the native per-output pixel grid.
    logical: Rect,
}

#[derive(Clone)]
pub struct WaylandDesktop {
    tool: CaptureTool,
    monitor: bool,
    wayland_input: bool,
    restore_token: bool,
    driver: Arc<tokio::sync::OnceCell<CaptureDriver>>,
}

#[derive(Clone)]
struct CaptureDriver {
    core: Arc<DesktopCore>,
    capture: Arc<Mutex<CaptureSession>>,
}

enum CaptureSession {
    Single { tool: CaptureTool, bounds: Rect },
    Plasma(Box<Plasma>),
    Hyprland(Vec<WaylandMonitor>),
    Portal(portal::Session),
}

struct Plasma {
    watcher: kwin::OutputWatcher,
    outputs: Vec<LogicalOutput>,
    monitors: Vec<WaylandMonitor>,
    source: OutputCapture,
}

enum OutputCapture {
    Grim,
    KWin(KWinWorker),
    Spectacle,
}

pub fn connect() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    Ok(Arc::new(WaylandDesktop::new()?))
}

/// Which capture mechanism this desktop session uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureTool {
    Grim,
    KWin,
    Spectacle,
    Portal,
}

impl CaptureTool {
    /// KWin does not implement wlr-screencopy, so KDE sessions call KWin's
    /// ScreenShot2 D-Bus interface directly, then the portal or Spectacle.
    /// GNOME uses the portal. wlroots compositors use grim.
    pub fn detect() -> Self {
        Self::detect_from(
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
            std::env::var("DESKTOP_SESSION").ok().as_deref(),
            std::env::var("KDE_FULL_SESSION").ok().as_deref(),
            std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref(),
            std::env::var("SWAYSOCK").ok().as_deref(),
        )
    }

    fn detect_from(
        current_desktop: Option<&str>,
        desktop_session: Option<&str>,
        kde_full_session: Option<&str>,
        hyprland: Option<&str>,
        sway: Option<&str>,
    ) -> Self {
        let active = |value: Option<&str>| value.is_some_and(|value| !value.trim().is_empty());
        if active(hyprland) || active(sway) {
            return Self::Grim;
        }
        Self::from_session(current_desktop, desktop_session, kde_full_session)
    }

    fn from_session(
        current_desktop: Option<&str>,
        desktop_session: Option<&str>,
        kde_full_session: Option<&str>,
    ) -> Self {
        let mentions_kde = |value: &str| {
            value.split(':').any(|part| {
                let part = part.trim().to_ascii_lowercase();
                part == "kde" || part.contains("plasma")
            })
        };
        let mentions_gnome = |value: &str| {
            value.split(':').any(|part| {
                let part = part.trim().to_ascii_lowercase();
                part.contains("gnome") || part == "ubuntu"
            })
        };
        // XDG_CURRENT_DESKTOP describes the compositor this client is actually
        // running in. DESKTOP_SESSION and KDE_FULL_SESSION can leak in from a
        // parent Plasma session when a nested compositor starts, so they are
        // only consulted when XDG_CURRENT_DESKTOP is absent.
        if let Some(current) = current_desktop
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return if mentions_kde(current) {
                Self::KWin
            } else if mentions_gnome(current) {
                Self::Portal
            } else {
                Self::Grim
            };
        }
        if desktop_session.is_some_and(mentions_gnome) {
            return Self::Portal;
        }
        if desktop_session.is_some_and(mentions_kde)
            || kde_full_session.is_some_and(|value| value.eq_ignore_ascii_case("true"))
        {
            Self::KWin
        } else {
            Self::Grim
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Grim => "grim",
            Self::KWin => "KWin ScreenShot2",
            Self::Portal => "ScreenCast portal (PipeWire)",
            Self::Spectacle => "spectacle",
        }
    }

    /// External binary needed by this mechanism, if any.
    pub fn command(self) -> Option<&'static str> {
        match self {
            Self::Grim => Some("grim"),
            Self::KWin => None,
            Self::Portal => Some("gst-launch-1.0"),
            Self::Spectacle => Some("spectacle"),
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Self::Grim => {
                "screen capture on Wayland needs `grim`. Install it with your package manager \
                 (pacman -S grim, apt install grim, dnf install grim)"
            }
            Self::KWin => "KWin ScreenShot2 is not available",
            Self::Portal => {
                "Wayland ScreenCast needs the desktop portal, PipeWire and GStreamer (gst-launch-1.0, pipewiresrc, videorate, videoconvert and pngenc)"
            }
            Self::Spectacle => {
                "screen capture on KDE Wayland needs `spectacle`. Install it with your package manager \
                 (pacman -S spectacle, apt install spectacle, dnf install spectacle)"
            }
        }
    }

    fn timeout(self) -> Duration {
        match self {
            // A healthy grim capture takes well under a second. Anything this
            // slow means a wedged compositor, and waiting longer would hang
            // `doctor` and the session.
            Self::Grim => Duration::from_secs(10),
            Self::KWin => KWIN_TIMEOUT,
            Self::Portal => Duration::from_secs(60),
            // Spectacle starts a Qt process and PNG-encodes the whole desktop,
            // which takes a few seconds on a large multi-monitor setup.
            Self::Spectacle => Duration::from_secs(30),
        }
    }
}

const KWIN_SERVICE: &str = "org.kde.KWin";
const KWIN_PATH: &str = "/org/kde/KWin/ScreenShot2";
const KWIN_INTERFACE: &str = "org.kde.KWin.ScreenShot2";
const KWIN_NO_AUTHORIZED: &str = "org.kde.KWin.ScreenShot2.Error.NoAuthorized";
const KWIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `command` to completion, but never longer than `timeout`. On timeout
/// the child is killed and reaped, so nothing is left running or defunct.
pub(super) fn output_within(
    command: &mut std::process::Command,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;

    // Drain both pipes on their own threads. A PNG is megabytes, and a full
    // pipe would block the child forever.
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take().expect("stdout is piped"));
    let stderr = drain(child.stderr.take().expect("stderr is piped"));

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn launch_error(tool: CaptureTool, error: std::io::Error) -> DesktopError {
    match error.kind() {
        std::io::ErrorKind::NotFound => DesktopError::Unavailable(tool.install_hint().into()),
        std::io::ErrorKind::TimedOut => DesktopError::Unavailable(format!(
            "{} did not answer within {}s. The compositor may be unresponsive",
            tool.name(),
            tool.timeout().as_secs()
        )),
        _ => DesktopError::Unavailable(format!("{}: {error}", tool.name())),
    }
}

fn exit_error(tool: CaptureTool, status: &std::process::ExitStatus, stderr: &[u8]) -> DesktopError {
    let stderr = String::from_utf8_lossy(stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        DesktopError::Unavailable(format!("{} exited with {status}", tool.name()))
    } else {
        DesktopError::Unavailable(detail.to_owned())
    }
}

fn decode_png(bytes: &[u8]) -> Result<RgbaImage, DesktopError> {
    image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .map(|img| img.into_rgba8())
        .map_err(|e| DesktopError::Backend(e.to_string()))
}

fn grim_frame() -> Result<RgbaImage, DesktopError> {
    grim_command(&["-t", "png", "-"])
}

fn grim_output_frame(output: &MonitorInfo) -> Result<RgbaImage, DesktopError> {
    // grim's default greatest-output scale has a 1x floor.
    let scale = output.scale_factor.to_string();
    grim_command(&["-o", &output.id, "-s", &scale, "-t", "png", "-"])
}

fn grim_command(args: &[&str]) -> Result<RgbaImage, DesktopError> {
    let tool = CaptureTool::Grim;
    let output = output_within(
        std::process::Command::new("grim").args(args),
        tool.timeout(),
    )
    .map_err(|e| launch_error(tool, e))?;
    if !output.status.success() {
        return Err(grim_exit_error(&output.status, &output.stderr));
    }
    decode_png(&output.stdout)
}

fn grim_exit_error(status: &std::process::ExitStatus, stderr: &[u8]) -> DesktopError {
    let stderr = String::from_utf8_lossy(stderr);
    let detail = stderr.trim();
    if detail.contains("wlr-screencopy") {
        DesktopError::Unavailable(format!(
            "this compositor does not support wlr-screencopy, which grim requires; \
             use a wlroots compositor, KDE Plasma or GNOME with ScreenCast: {detail}"
        ))
    } else {
        exit_error(CaptureTool::Grim, status, stderr.as_bytes())
    }
}

/// A temporary directory created with mode 0700, so the screenshot inside is
/// never readable by other users and is removed after decoding or on error.
struct TempShot {
    dir: PathBuf,
    config: PathBuf,
    path: PathBuf,
}

impl TempShot {
    fn new() -> Result<Self, DesktopError> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("deskdive-shot-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| {
                DesktopError::Unavailable(format!(
                    "cannot create a screenshot directory in {}: {e}",
                    base.display()
                ))
            })?;
        let config = dir.join("config");
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&config) {
            let _ = std::fs::remove_dir(&dir);
            return Err(DesktopError::Unavailable(format!(
                "cannot create a spectacle config directory in {}: {e}",
                dir.display()
            )));
        }
        let path = dir.join("screen.png");
        Ok(Self { dir, config, path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn config_path(&self) -> &Path {
        &self.config
    }
}

impl Drop for TempShot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spectacle_command(shot: &TempShot) -> std::process::Command {
    let mut command = std::process::Command::new("spectacle");
    command
        .args([
            "--background",
            "--nonotify",
            "--fullscreen",
            "--new-instance",
            "--output",
        ])
        .arg(shot.path())
        .env("XDG_CONFIG_HOME", shot.config_path());
    command
}

fn spectacle_frame() -> Result<RgbaImage, DesktopError> {
    let tool = CaptureTool::Spectacle;
    let shot = TempShot::new()?;
    let mut command = spectacle_command(&shot);
    let output = output_within(&mut command, tool.timeout()).map_err(|e| launch_error(tool, e))?;
    if !output.status.success() {
        return Err(exit_error(tool, &output.status, &output.stderr));
    }
    let bytes = std::fs::read(shot.path()).map_err(|e| {
        DesktopError::Unavailable(format!("spectacle did not write a screenshot: {e}"))
    })?;
    decode_png(&bytes)
}

#[derive(Clone, Copy, Debug)]
struct KWinMeta {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
    scale: f64,
}

#[derive(Clone, Copy, Debug)]
struct KWinLayout {
    height: usize,
    stride: usize,
    row: usize,
    length: usize,
}

impl KWinMeta {
    fn from_results(results: &HashMap<String, OwnedVariant>) -> Result<Self, DesktopError> {
        if let Some(kind) = results.get("type") {
            let kind: &str = kind.try_into().map_err(|_| {
                DesktopError::Backend("KWin ScreenShot2 reply has an invalid type".into())
            })?;
            if kind != "raw" {
                return Err(DesktopError::Backend(format!(
                    "KWin ScreenShot2 returned unsupported image type {kind}"
                )));
            }
        }
        let get = |key: &str| -> Result<u32, DesktopError> {
            let value = results.get(key).ok_or_else(|| {
                DesktopError::Backend(format!("KWin ScreenShot2 reply is missing {key}"))
            })?;
            u32::try_from(value).map_err(|_| {
                DesktopError::Backend(format!("KWin ScreenShot2 reply has an invalid {key}"))
            })
        };
        let scale = results.get("scale").ok_or_else(|| {
            DesktopError::Backend("KWin ScreenShot2 reply is missing scale".into())
        })?;
        let scale = f64::try_from(scale).map_err(|_| {
            DesktopError::Backend("KWin ScreenShot2 reply has an invalid scale".into())
        })?;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid scale {scale}"
            )));
        }
        let meta = Self {
            format: get("format")?,
            width: get("width")?,
            height: get("height")?,
            stride: get("stride")?,
            scale,
        };
        meta.layout()?;
        Ok(meta)
    }

    fn layout(&self) -> Result<KWinLayout, DesktopError> {
        let width =
            usize::try_from(self.width).map_err(|_| DesktopError::Backend("width".into()))?;
        let height =
            usize::try_from(self.height).map_err(|_| DesktopError::Backend("height".into()))?;
        let stride =
            usize::try_from(self.stride).map_err(|_| DesktopError::Backend("stride".into()))?;
        if width == 0 || height == 0 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid geometry {}x{} stride {}",
                self.width, self.height, self.stride
            )));
        }
        let row = width
            .checked_mul(4)
            .ok_or_else(|| DesktopError::Backend("width overflow".into()))?;
        if stride < row {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid geometry {}x{} stride {}",
                self.width, self.height, self.stride
            )));
        }
        let length = stride
            .checked_mul(height)
            .ok_or_else(|| DesktopError::Backend("KWin ScreenShot2 frame size overflow".into()))?;
        Ok(KWinLayout {
            height,
            stride,
            row,
            length,
        })
    }
}

fn kwin_not_authorized(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, _) if name.as_str() == KWIN_NO_AUTHORIZED)
}

/// D-Bus error names that mean the compositor service or bus is unavailable.
/// KWin's own errors (InvalidScreen, InvalidArgument, Cancelled) are protocol
/// failures for a live compositor and must not downgrade the capture backend.
fn kwin_dbus_unavailable_name(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.Timeout"
            | "org.freedesktop.DBus.Error.TimedOut"
            | "org.freedesktop.DBus.Error.Disconnected"
            | "org.freedesktop.DBus.Error.NoServer"
            | "org.freedesktop.DBus.Error.IOError"
            | "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.AccessDenied"
    )
}

fn kwin_dbus_unavailable(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::FDO(error) => matches!(
            error.as_ref(),
            zbus::fdo::Error::ServiceUnknown(_)
                | zbus::fdo::Error::NameHasNoOwner(_)
                | zbus::fdo::Error::NoReply(_)
                | zbus::fdo::Error::Timeout(_)
                | zbus::fdo::Error::TimedOut(_)
                | zbus::fdo::Error::Disconnected(_)
                | zbus::fdo::Error::NoServer(_)
                | zbus::fdo::Error::IOError(_)
                | zbus::fdo::Error::UnknownObject(_)
                | zbus::fdo::Error::UnknownInterface(_)
                | zbus::fdo::Error::UnknownMethod(_)
                | zbus::fdo::Error::AccessDenied(_)
        ),
        zbus::Error::MethodError(name, _, _) => kwin_dbus_unavailable_name(name.as_str()),
        zbus::Error::InputOutput(_) => true,
        _ => false,
    }
}

fn kwin_call_error(error: zbus::Error) -> KWinCallError {
    if kwin_not_authorized(&error) {
        return KWinCallError::NotAuthorized(error);
    }
    let message = format!("KWin ScreenShot2 failed: {}", kwin_dbus_error(&error));
    if kwin_dbus_unavailable(&error) {
        KWinCallError::Failed(DesktopError::Unavailable(message))
    } else {
        KWinCallError::Failed(DesktopError::Backend(message))
    }
}

fn kwin_dbus_error(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, message, _) => match message {
            Some(message) if !message.is_empty() => format!("{name}: {message}"),
            _ => name.to_string(),
        },
        other => other.to_string(),
    }
}

fn kwin_timeout() -> DesktopError {
    DesktopError::Unavailable(format!(
        "KWin ScreenShot2 did not answer within {}s. The compositor may be unresponsive",
        KWIN_TIMEOUT.as_secs()
    ))
}

fn kwin_unauthorized_error(error: &zbus::Error) -> DesktopError {
    DesktopError::Unavailable(format!(
        "KWin ScreenShot2 did not authorize DeskDive ({}); run \
         `deskdive register` to install ~/.local/share/applications/deskdive.desktop \
         with X-KDE-DBUS-Restricted-Interfaces={KWIN_INTERFACE}",
        kwin_dbus_error(error)
    ))
}

#[derive(Debug)]
enum KWinCallError {
    NotAuthorized(zbus::Error),
    Failed(DesktopError),
}

async fn kwin_call_once(
    connection: &zbus::Connection,
    screen: &str,
) -> Result<(UnixStream, KWinMeta), KWinCallError> {
    let (read_stream, write_stream) = UnixStream::pair().map_err(|e| {
        KWinCallError::Failed(DesktopError::Backend(format!(
            "cannot create KWin screenshot socket: {e}"
        )))
    })?;
    // Capture each monitor at its own native pixel resolution, with its real
    // scale reported back so capture, overlay and pointer dispatch can share
    // one explicit pixel contract.
    let options = HashMap::from([
        ("include-cursor", Variant::from(false)),
        ("native-resolution", Variant::from(true)),
    ]);
    let body = (screen, options, Fd::from(write_stream.as_fd()));
    let reply = connection
        .call_method(
            Some(KWIN_SERVICE),
            KWIN_PATH,
            Some(KWIN_INTERFACE),
            "CaptureScreen",
            &body,
        )
        .await
        .map_err(kwin_call_error)?;
    drop(write_stream);
    let results: HashMap<String, OwnedVariant> = reply.body().deserialize().map_err(|e| {
        KWinCallError::Failed(DesktopError::Backend(format!(
            "KWin ScreenShot2 returned an invalid reply: {e}"
        )))
    })?;
    let meta = KWinMeta::from_results(&results).map_err(KWinCallError::Failed)?;
    Ok((read_stream, meta))
}

fn capture_runtime() -> Result<tokio::runtime::Runtime, DesktopError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| DesktopError::Backend(format!("cannot start Wayland capture runtime: {e}")))
}

/// One native-resolution monitor capture plus the compositor's reported scale.
struct KWinCapture {
    image: RgbaImage,
    scale: f64,
}

type KWinFrames = Result<HashMap<String, KWinCapture>, DesktopError>;

struct KWinRequest {
    screens: Vec<String>,
    deadline: Instant,
    reply: mpsc::SyncSender<KWinFrames>,
}

/// Plasma serializes observations. Keep one runtime and bus for the session,
/// with one pending request at most if a previous caller timed out.
struct KWinWorker {
    requests: Option<tokio::sync::mpsc::Sender<KWinRequest>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl KWinWorker {
    fn start(bus: zbus::connection::Builder<'static>) -> Result<Self, DesktopError> {
        let (requests, mut queue) = tokio::sync::mpsc::channel::<KWinRequest>(1);
        let thread = std::thread::Builder::new()
            .name("kwin-screenshot".into())
            .spawn(move || {
                let result =
                    capture_runtime().and_then(|rt| rt.block_on(Self::run(bus, &mut queue)));
                // Preserve the initial bus error for the monitor probe, which
                // decides whether to try the portal.
                if let Err(error) = result
                    && let Some(request) = queue.blocking_recv()
                {
                    let _ = request.reply.send(Err(error));
                }
            })
            .map_err(|e| DesktopError::Backend(format!("cannot start KWin capture thread: {e}")))?;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
        })
    }

    async fn run(
        bus: zbus::connection::Builder<'static>,
        queue: &mut tokio::sync::mpsc::Receiver<KWinRequest>,
    ) -> Result<(), DesktopError> {
        let connection = tokio::time::timeout(KWIN_TIMEOUT, bus.build())
            .await
            .map_err(|_| kwin_timeout())?
            .map_err(|error| {
                DesktopError::Unavailable(format!(
                    "KWin ScreenShot2 cannot connect to the session bus: {error}"
                ))
            })?;
        while let Some(request) = queue.recv().await {
            let frames = kwin_capture_screens(&connection, request.screens, request.deadline).await;
            let _ = request.reply.send(frames);
        }
        Ok(())
    }

    fn capture(&self, screens: Vec<String>) -> KWinFrames {
        let deadline = Instant::now() + KWIN_TIMEOUT;
        let (reply, result) = mpsc::sync_channel(1);
        let stopped =
            || DesktopError::Backend("KWin ScreenShot2 worker stopped unexpectedly".into());
        self.requests
            .as_ref()
            .unwrap()
            .try_send(KWinRequest {
                screens,
                deadline,
                reply,
            })
            .map_err(|err| match err {
                tokio::sync::mpsc::error::TrySendError::Full(_) => kwin_timeout(),
                tokio::sync::mpsc::error::TrySendError::Closed(_) => stopped(),
            })?;
        result
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => kwin_timeout(),
                mpsc::RecvTimeoutError::Disconnected => stopped(),
            })?
    }
}

impl Drop for KWinWorker {
    fn drop(&mut self) {
        self.requests.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One deadline covers all native-resolution monitors in the frame.
async fn kwin_capture_screens(
    connection: &zbus::Connection,
    screens: Vec<String>,
    deadline: Instant,
) -> KWinFrames {
    let mut output = HashMap::with_capacity(screens.len());
    for screen in screens {
        if Instant::now() >= deadline {
            return Err(kwin_timeout());
        }
        let call =
            tokio::time::timeout_at(deadline.into(), kwin_call_once(connection, &screen)).await;
        let (stream, meta) = match call {
            Ok(Ok(reply)) => reply,
            Ok(Err(KWinCallError::NotAuthorized(error))) => {
                return Err(kwin_unauthorized_error(&error));
            }
            Ok(Err(KWinCallError::Failed(error))) => return Err(error),
            Err(_) => return Err(kwin_timeout()),
        };
        let data = read_kwin_stream(stream, &meta, deadline)?;
        let image = decode_kwin_frame(meta, data)?;
        output.insert(
            screen,
            KWinCapture {
                image,
                scale: meta.scale,
            },
        );
    }
    Ok(output)
}

fn read_kwin_stream(
    mut stream: UnixStream,
    meta: &KWinMeta,
    deadline: Instant,
) -> Result<Vec<u8>, DesktopError> {
    let layout = meta.layout()?;
    if layout.length > 1 << 30 {
        return Err(DesktopError::Backend(format!(
            "KWin ScreenShot2 image is too large ({} bytes)",
            layout.length
        )));
    }
    let mut data = vec![0u8; layout.length];
    let mut filled = 0;
    while filled < layout.length {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(kwin_timeout());
        }
        stream.set_read_timeout(Some(remaining)).map_err(|e| {
            DesktopError::Backend(format!("cannot set KWin screenshot read timeout: {e}"))
        })?;
        match stream.read(&mut data[filled..]) {
            Ok(0) => {
                return Err(DesktopError::Backend(
                    "KWin ScreenShot2 sent a truncated frame".into(),
                ));
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(kwin_timeout());
            }
            Err(error) => {
                return Err(DesktopError::Backend(format!(
                    "KWin ScreenShot2 frame read failed: {error}"
                )));
            }
        }
    }
    Ok(data)
}

fn unpremultiply(pixel: &mut [u8]) {
    let alpha = u16::from(pixel[3]);
    if alpha == 0 {
        pixel[..3].fill(0);
    } else if alpha != 255 {
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

fn decode_kwin_frame(meta: KWinMeta, mut data: Vec<u8>) -> Result<RgbaImage, DesktopError> {
    let layout = meta.layout()?;
    if data.len() != layout.length {
        return Err(DesktopError::Backend(format!(
            "KWin ScreenShot2 frame size does not match {}x{} stride {}",
            meta.width, meta.height, meta.stride
        )));
    }
    if layout.stride != layout.row {
        let mut packed = Vec::with_capacity(layout.row.saturating_mul(layout.height));
        for y in 0..layout.height {
            let start = y * layout.stride;
            packed.extend_from_slice(&data[start..start + layout.row]);
        }
        data = packed;
    }
    match meta.format {
        // QImage::Format_RGB32: B,G,R,0xff
        4 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
        }
        // QImage::Format_ARGB32: B,G,R,A
        5 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        // QImage::Format_ARGB32_Premultiplied: B,G,R,A (premultiplied)
        6 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                unpremultiply(pixel);
            }
        }
        // QImage::Format_RGBX8888: R,G,B,X
        16 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        // QImage::Format_RGBA8888: R,G,B,A
        17 => {}
        // QImage::Format_RGBA8888_Premultiplied: R,G,B,A (premultiplied)
        18 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                unpremultiply(pixel);
            }
        }
        format => {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned unsupported QImage format {format}"
            )));
        }
    }
    RgbaImage::from_raw(meta.width, meta.height, data).ok_or_else(|| {
        DesktopError::Backend(format!(
            "KWin ScreenShot2 returned a {}x{} frame with the wrong byte length",
            meta.width, meta.height
        ))
    })
}

fn extent(frame: &RgbaImage) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: frame.width(),
        height: frame.height(),
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    let end = |start: i32, len: u32| i64::from(start) + i64::from(len);
    i64::from(a.x) < end(b.x, b.width)
        && i64::from(b.x) < end(a.x, a.width)
        && i64::from(a.y) < end(b.y, b.height)
        && i64::from(b.y) < end(a.y, a.height)
}

fn sum_rects<'a>(rects: impl Iterator<Item = &'a Rect>, what: &str) -> Result<Rect, DesktopError> {
    let mut iter = rects;
    let first = iter
        .next()
        .ok_or_else(|| DesktopError::Unavailable(format!("no {what}")))?;
    if first.width == 0 || first.height == 0 {
        return Err(DesktopError::Backend(format!("empty {what} rectangle")));
    }
    let mut left = i64::from(first.x);
    let mut top = i64::from(first.y);
    let mut right = left + i64::from(first.width);
    let mut bottom = top + i64::from(first.height);
    for rect in iter {
        if rect.width == 0 || rect.height == 0 {
            return Err(DesktopError::Backend(format!("empty {what} rectangle")));
        }
        left = left.min(i64::from(rect.x));
        top = top.min(i64::from(rect.y));
        right = right.max(i64::from(rect.x) + i64::from(rect.width));
        bottom = bottom.max(i64::from(rect.y) + i64::from(rect.height));
    }
    let width = u32::try_from(right - left)
        .map_err(|_| DesktopError::Backend(format!("{what} width overflow")))?;
    let height = u32::try_from(bottom - top)
        .map_err(|_| DesktopError::Backend(format!("{what} height overflow")))?;
    let x = i32::try_from(left).map_err(|_| DesktopError::Backend(format!("{what} x overflow")))?;
    let y = i32::try_from(top).map_err(|_| DesktopError::Backend(format!("{what} y overflow")))?;
    Ok(Rect {
        x,
        y,
        width,
        height,
    })
}

fn monitor_union(monitors: &[WaylandMonitor]) -> Result<Rect, DesktopError> {
    sum_rects(monitors.iter().map(|m| &m.info.bounds), "monitor bounds")
}

fn logical_union(monitors: &[WaylandMonitor]) -> Result<Rect, DesktopError> {
    sum_rects(
        monitors.iter().map(|m| &m.logical),
        "logical monitor bounds",
    )
}

/// Project signed compositor coordinates onto the common pixel grid. Work
/// outwards from zero so a rounded logical extent cannot move the origin.
fn output_origins(outputs: &[LogicalOutput], peak: f64, vertical: bool) -> Vec<f64> {
    let axis = |i: usize| {
        let o = &outputs[i];
        let Rect {
            x,
            y,
            width,
            height,
        } = o.logical;
        let (start, len, native, cross, span) = if vertical {
            (y, height, o.native.1, x, width)
        } else {
            (x, width, o.native.0, y, height)
        };
        let start = i64::from(start);
        let cross = i64::from(cross);
        (
            start..start + i64::from(len),
            cross..cross + i64::from(span),
            f64::from(native),
        )
    };
    let mut order: Vec<_> = (0..outputs.len()).collect();
    order.sort_by_key(|&i| {
        let start = axis(i).0.start;
        (start >= 0, start.abs())
    });
    let mut origins = vec![0.; outputs.len()];
    for (index, &i) in order.iter().enumerate() {
        let (range, cross, native) = axis(i);
        let backwards = range.start < 0;
        let sign = if backwards { -1. } else { 1. };
        let mut origin = (range.start as f64 * peak).round();
        if backwards && range.end == 0 && outputs[i].scale == peak {
            origin = -native;
        }
        let mut seam: Option<f64> = None;
        let mut limit = f64::NEG_INFINITY;
        for &j in &order[..index] {
            let (other, across, pixels) = axis(j);
            if cross.start >= across.end || across.start >= cross.end {
                continue;
            }
            let (gap, extent, scale) = if backwards {
                (other.start - range.end, native, outputs[i].scale)
            } else {
                (range.start - other.end, pixels, outputs[j].scale)
            };
            if gap < 0 {
                continue;
            }
            // Only a touching output that fills its grid cell anchors a seam.
            // Lower-DPI displays keep their unused space, and even a one-unit
            // compositor gap must leave at least one unaddressable pixel.
            let edge = sign * origins[j] + extent;
            if gap == 0 && scale == peak {
                seam = Some(seam.map_or(edge, |s| s.max(edge)));
            }
            limit = limit.max(edge + f64::from(gap > 0));
        }
        origins[i] = sign * seam.unwrap_or(sign * origin).max(limit);
    }
    origins
}

fn place_monitors(mut facts: Vec<LogicalOutput>) -> Result<Vec<WaylandMonitor>, DesktopError> {
    if facts.is_empty() {
        return Err(DesktopError::Unavailable("no Wayland monitors".into()));
    }
    let mut peak = 0.0_f64;
    for fact in &facts {
        if !fact.scale.is_finite() || fact.scale <= 0.0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has invalid scale {}",
                fact.name, fact.scale
            )));
        }
        if fact.logical.width == 0 || fact.logical.height == 0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has an empty logical rectangle",
                fact.name
            )));
        }
        peak = peak.max(fact.scale);
    }
    facts.sort_by(|a, b| {
        (a.logical.x, a.logical.y, &a.name).cmp(&(b.logical.x, b.logical.y, &b.name))
    });
    let xs = output_origins(&facts, peak, false);
    let ys = output_origins(&facts, peak, true);
    let mut monitors = Vec::with_capacity(facts.len());
    for (index, fact) in facts.into_iter().enumerate() {
        let (width, height) = fact.native;
        if width == 0 || height == 0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has invalid native size {width}x{height}",
                fact.name
            )));
        }
        let (x, y) = (xs[index], ys[index]);
        if !x.is_finite()
            || !y.is_finite()
            || x < f64::from(i32::MIN)
            || x > f64::from(i32::MAX)
            || y < f64::from(i32::MIN)
            || y > f64::from(i32::MAX)
        {
            return Err(DesktopError::Backend(format!(
                "monitor {} position is outside the desktop",
                fact.name
            )));
        }
        let bounds = Rect {
            x: x as i32,
            y: y as i32,
            width,
            height,
        };
        if bounds.x.checked_add_unsigned(width - 1).is_none()
            || bounds.y.checked_add_unsigned(height - 1).is_none()
        {
            return Err(DesktopError::Backend(format!(
                "monitor {} bounds overflow",
                fact.name
            )));
        }
        monitors.push(WaylandMonitor {
            info: MonitorInfo {
                id: fact.name,
                bounds,
                scale_factor: fact.scale,
                primary: index == 0,
                work_area: None,
            },
            logical: fact.logical,
        });
    }
    Ok(monitors)
}

/// Use the same physical coordinate space for layer-shell and desktop capture.
pub(crate) fn overlay_monitors(
    outputs: &[LogicalOutput],
) -> Result<Vec<MonitorInfo>, DesktopError> {
    Ok(fallback_monitors_from_outputs(outputs)?
        .into_iter()
        .map(|m| m.info)
        .collect())
}

fn fallback_monitors_from_outputs(
    outputs: &[LogicalOutput],
) -> Result<Vec<WaylandMonitor>, DesktopError> {
    place_monitors(outputs.to_vec())
}

fn init_kwin_monitors(
    worker: &KWinWorker,
    outputs: &[LogicalOutput],
) -> Result<Vec<WaylandMonitor>, DesktopError> {
    let by_name = worker.capture(outputs.iter().map(|output| output.name.clone()).collect())?;
    let mut facts = Vec::with_capacity(outputs.len());
    for output in outputs {
        let captured = by_name.get(&output.name).ok_or_else(|| {
            DesktopError::Backend(format!(
                "KWin ScreenShot2 did not return screen {}",
                output.name
            ))
        })?;
        facts.push(LogicalOutput {
            name: output.name.clone(),
            logical: output.logical,
            native: captured.image.dimensions(),
            scale: captured.scale,
        });
    }
    let monitors = place_monitors(facts)?;
    Ok(monitors)
}

fn copy_monitor(canvas: &mut RgbaImage, bounds: Rect, source: &RgbaImage, monitor: Rect) {
    let left = i64::from(bounds.x).max(i64::from(monitor.x));
    let top = i64::from(bounds.y).max(i64::from(monitor.y));
    let right = (i64::from(bounds.x) + i64::from(bounds.width))
        .min(i64::from(monitor.x) + i64::from(monitor.width));
    let bottom = (i64::from(bounds.y) + i64::from(bounds.height))
        .min(i64::from(monitor.y) + i64::from(monitor.height));
    if right <= left || bottom <= top {
        return;
    }
    let width = (right - left) as usize;
    let height = (bottom - top) as usize;
    let src_x = (left - i64::from(monitor.x)) as u32;
    let src_y = (top - i64::from(monitor.y)) as u32;
    let dst_x = (left - i64::from(bounds.x)) as u32;
    let dst_y = (top - i64::from(bounds.y)) as u32;
    let row_bytes = width * 4;
    let src_width = source.width() as usize;
    let dst_width = canvas.width() as usize;
    let source_bytes = source.as_raw();
    let target = canvas.as_mut();
    for row in 0..height {
        let src_start = ((src_y as usize + row) * src_width + src_x as usize) * 4;
        let dst_start = ((dst_y as usize + row) * dst_width + dst_x as usize) * 4;
        target[dst_start..dst_start + row_bytes]
            .copy_from_slice(&source_bytes[src_start..src_start + row_bytes]);
    }
}

fn blank_canvas(bounds: Rect) -> Result<RgbaImage, DesktopError> {
    if bounds.width == 0 || bounds.height == 0 {
        return Err(DesktopError::InvalidInput(format!("bounds {bounds:?}")));
    }
    let pixels = (bounds.width as usize)
        .checked_mul(bounds.height as usize)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| DesktopError::Backend("capture canvas is too large".into()))?;
    if pixels > 1 << 30 {
        return Err(DesktopError::Backend(format!(
            "capture canvas is too large ({} bytes)",
            pixels
        )));
    }
    Ok(RgbaImage::from_pixel(
        bounds.width,
        bounds.height,
        image::Rgba([0, 0, 0, 255]),
    ))
}

fn capture_targets(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<Vec<&WaylandMonitor>, DesktopError> {
    if bounds.width == 0
        || bounds.height == 0
        || bounds.x.checked_add_unsigned(bounds.width - 1).is_none()
        || bounds.y.checked_add_unsigned(bounds.height - 1).is_none()
    {
        return Err(DesktopError::InvalidInput(format!("bounds {bounds:?}")));
    }
    let hit: Vec<&WaylandMonitor> = monitors
        .iter()
        .filter(|monitor| overlaps(monitor.info.bounds, bounds))
        .collect();
    if hit.is_empty() {
        return Err(DesktopError::Backend(
            "capture bounds are outside every monitor".into(),
        ));
    }
    Ok(hit)
}

fn capture_kwin_region(
    worker: &KWinWorker,
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    let hit = capture_targets(monitors, bounds)?;
    let mut canvas = blank_canvas(bounds)?;
    let captures = worker.capture(hit.iter().map(|monitor| monitor.info.id.clone()).collect())?;
    for monitor in hit {
        let captured = captures.get(&monitor.info.id).ok_or_else(|| {
            DesktopError::Backend(format!(
                "KWin ScreenShot2 did not return screen {}",
                monitor.info.id
            ))
        })?;
        if captured.image.dimensions() != (monitor.info.bounds.width, monitor.info.bounds.height) {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 screen {} returned {}x{}, expected {}x{}",
                monitor.info.id,
                captured.image.width(),
                captured.image.height(),
                monitor.info.bounds.width,
                monitor.info.bounds.height
            )));
        }
        if (captured.scale - monitor.info.scale_factor).abs() > 0.02 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 screen {} changed scale from {} to {}",
                monitor.info.id, monitor.info.scale_factor, captured.scale
            )));
        }
        copy_monitor(&mut canvas, bounds, &captured.image, monitor.info.bounds);
    }
    Ok(canvas)
}

fn capture_grim_region(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    capture_grim_with(monitors, bounds, &mut grim_output_frame, &mut grim_frame)
}

fn capture_grim_with(
    monitors: &[WaylandMonitor],
    bounds: Rect,
    per_output: &mut impl FnMut(&MonitorInfo) -> Result<RgbaImage, DesktopError>,
    full_desktop: &mut impl FnMut() -> Result<RgbaImage, DesktopError>,
) -> Result<RgbaImage, DesktopError> {
    let hit = capture_targets(monitors, bounds)?;
    let mut canvas = blank_canvas(bounds)?;
    let mut mapped_all = true;
    for monitor in &hit {
        let Ok(shot) = per_output(&monitor.info) else {
            mapped_all = false;
            break;
        };
        if shot.dimensions() != (monitor.info.bounds.width, monitor.info.bounds.height) {
            mapped_all = false;
            break;
        }
        copy_monitor(&mut canvas, bounds, &shot, monitor.info.bounds);
    }
    if mapped_all {
        return Ok(canvas);
    }
    logical_union(monitors)?;
    let frame = full_desktop()?;
    map_spectacle_frame(&frame, monitors, bounds)
}

fn capture_spectacle_region(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    // Reject invalid regions and empty monitor hits before paying for a
    // multi-second Spectacle subprocess.
    capture_targets(monitors, bounds)?;
    logical_union(monitors)?;
    let frame = spectacle_frame()?;
    map_spectacle_frame(&frame, monitors, bounds)
}

fn map_spectacle_frame(
    frame: &RgbaImage,
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    let workspace = logical_union(monitors)?;
    let scale_x = f64::from(frame.width()) / f64::from(workspace.width);
    let scale_y = f64::from(frame.height()) / f64::from(workspace.height);
    if !scale_x.is_finite()
        || !scale_y.is_finite()
        || scale_x <= 0.0
        || scale_y <= 0.0
        || (scale_x - scale_y).abs() > 0.02
    {
        return Err(DesktopError::Backend(format!(
            "spectacle returned {}x{} for logical desktop {}x{}; cannot map it onto the native monitor grid",
            frame.width(),
            frame.height(),
            workspace.width,
            workspace.height
        )));
    }
    let hit = capture_targets(monitors, bounds)?;
    let mut canvas = blank_canvas(bounds)?;
    for monitor in hit {
        let crop = workspace
            .project_region(monitor.logical, extent(frame))
            .ok_or_else(|| DesktopError::Backend("unmappable monitor crop".into()))?;
        let left = i64::from(bounds.x).max(i64::from(monitor.info.bounds.x));
        let top = i64::from(bounds.y).max(i64::from(monitor.info.bounds.y));
        let right = (i64::from(bounds.x) + i64::from(bounds.width))
            .min(i64::from(monitor.info.bounds.x) + i64::from(monitor.info.bounds.width));
        let bottom = (i64::from(bounds.y) + i64::from(bounds.height))
            .min(i64::from(monitor.info.bounds.y) + i64::from(monitor.info.bounds.height));
        let frame_stride = frame.width() as usize;
        let canvas_stride = canvas.width() as usize;
        let source = frame.as_raw();
        let target = canvas.as_mut();
        let source_xs: Vec<usize> = (left..right)
            .map(|dx| {
                let monitor_x = (dx - i64::from(monitor.info.bounds.x)) as u64;
                crop.x as usize
                    + (monitor_x * u64::from(crop.width) / u64::from(monitor.info.bounds.width))
                        as usize
            })
            .collect();
        let dst_x0 = (left - i64::from(bounds.x)) as usize;
        for dy in top..bottom {
            let monitor_y = (dy - i64::from(monitor.info.bounds.y)) as u64;
            let source_y = crop.y as usize
                + (monitor_y * u64::from(crop.height) / u64::from(monitor.info.bounds.height))
                    as usize;
            let source_row = source_y * frame_stride * 4;
            let dst_row = ((dy - i64::from(bounds.y)) as usize * canvas_stride + dst_x0) * 4;
            for (offset, source_x) in source_xs.iter().enumerate() {
                let src = source_row + source_x * 4;
                let dst = dst_row + offset * 4;
                target[dst..dst + 4].copy_from_slice(&source[src..src + 4]);
            }
        }
    }
    Ok(canvas)
}

fn unavailable() -> DesktopError {
    DesktopError::Unavailable("Wayland input".into())
}

fn kwin_error_is_unavailable(error: &DesktopError) -> bool {
    matches!(error, DesktopError::Unavailable(_))
}

impl Plasma {
    fn refresh(&mut self) -> Result<(), DesktopError> {
        let outputs = self.watcher.snapshot()?;
        if self.outputs != outputs {
            // ScreenShot2 reports the exact scale. Recalibrate only on a
            // topology change, never once per observation on a stable layout.
            let monitors = match &self.source {
                OutputCapture::KWin(worker) => init_kwin_monitors(worker, &outputs)?,
                _ => fallback_monitors_from_outputs(&outputs)?,
            };
            self.monitors = monitors;
            self.outputs = outputs;
        }
        Ok(())
    }

    fn capture(&mut self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        let result = match &self.source {
            OutputCapture::Spectacle => return capture_spectacle_region(&self.monitors, bounds),
            OutputCapture::Grim => capture_grim_region(&self.monitors, bounds),
            OutputCapture::KWin(worker) => capture_kwin_region(worker, &self.monitors, bounds),
        };
        match result {
            Ok(image) => Ok(image),
            Err(primary)
                if matches!(self.source, OutputCapture::KWin(_))
                    && kwin_error_is_unavailable(&primary) =>
            {
                let image = capture_spectacle_region(&self.monitors, bounds).map_err(|e| {
                    DesktopError::Unavailable(format!(
                        "{primary}; spectacle fallback also failed: {e}"
                    ))
                })?;
                tracing::warn!(kind = "kwin_unavailable", "spectacle_fallback");
                self.source = OutputCapture::Spectacle;
                Ok(image)
            }
            Err(error) => {
                // Native geometry may change before wl_output catches up.
                // Reject this frame and probe again on the next observation.
                self.outputs.clear();
                Err(error)
            }
        }
    }
}

/// A failed connection is distinct from a compositor without layer-shell.
pub fn has_layer_shell() -> Option<bool> {
    crate::overlay::wayland::has_layer_shell()
}

/// Read-only check for opt-in `[control] wayland_monitor = true` device access.
/// Callers must only invoke this when the user opted in.
pub fn probe_evdev_monitor() -> std::io::Result<usize> {
    physical::probe()
}

impl WaylandDesktop {
    /// Only warn in diagnostics. A genuinely black screen is a valid frame.
    pub fn blank_capture_diagnostic(frame: &RgbaImage) -> Option<&'static str> {
        frame.pixels().all(|p| p[0] | p[1] | p[2] == 0).then_some(
            "Check the selected monitor and retry with visible content. For ScreenCast, approve monitor sharing in the desktop portal."
        )
    }

    pub fn new() -> Result<Self, DesktopError> {
        Self::with_settings(&Default::default())
    }

    pub fn with_settings(settings: &crate::config::ControlSettings) -> Result<Self, DesktopError> {
        let tool = CaptureTool::detect();
        let driver = if matches!(tool, CaptureTool::KWin | CaptureTool::Portal) {
            Arc::default()
        } else {
            let driver = CaptureDriver::open(tool, settings.wayland_restore_token)?;
            Arc::new(tokio::sync::OnceCell::new_with(Some(driver)))
        };
        Ok(Self {
            monitor: settings.wayland_monitor,
            wayland_input: settings.wayland_input,
            restore_token: settings.wayland_restore_token,
            tool,
            driver,
        })
    }

    // Driver::monitors is shared by observation and input validation. Open
    // only for an actual frame request, before resolving the selected source.
    async fn for_capture(&self, request: &CaptureRequest) -> Result<&CaptureDriver, DesktopError> {
        if let Some((w, h)) = request.max_size
            && (w == 0 || h == 0)
        {
            return Err(DesktopError::InvalidInput(format!("max_size {w}x{h}")));
        }
        let tool = self.tool;
        let restore_token = self.restore_token;
        self.driver
            .get_or_try_init(|| async move {
                tokio::task::spawn_blocking(move || CaptureDriver::open(tool, restore_token))
                    .await
                    .map_err(|e| DesktopError::Backend(e.to_string()))?
            })
            .await
    }
}

impl DesktopBackend for WaylandDesktop {
    // Hyprland identifies only the focused window. Keep the default
    // configure_exclusions refusal for nonempty lists before portal startup.
    fn app_coverage(&self, _source: Rect, excluded_apps: &[String]) -> AppCoverage {
        if excluded_apps.is_empty() {
            return AppCoverage::Covered;
        }
        AppCoverage::Uncertain
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move { self.for_capture(&request).await?.observe(request).await })
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            self.for_capture(&request)
                .await?
                .observe_passive(request)
                .await
        })
    }

    fn capture_backend(&self) -> Option<&'static str> {
        match self.driver.get() {
            Some(driver) => Driver::capture_backend(driver),
            None => Some(self.tool.name()),
        }
    }

    fn capabilities(&self) -> Capabilities {
        // ScreenCast consent and the evdev opt-in prove neither clean exclusion
        // for Frame Tap nor a live takeover bound for native input.
        WaylandEvidence::default().capabilities(self.wayland_input)
    }

    // Stage 3 must override apply_paced() here so Calm never falls back to Standard.
    fn apply(
        &self,
        _: u64,
        _: Primitive,
        _: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        if self.monitor {
            return physical::WAYLAND_MONITOR.sync_scope(self.monitor, physical::events);
        }
        Box::pin(futures::stream::pending())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async { Ok(()) })
    }
}

impl CaptureDriver {
    fn open(tool: CaptureTool, restore_token: bool) -> Result<Self, DesktopError> {
        let session = match tool {
            CaptureTool::KWin => Self::new_kwin(restore_token)?,
            CaptureTool::Portal => CaptureSession::Portal(portal::Session::open(restore_token)?),
            _ => Self::new_grim()?,
        };
        Ok(Self {
            core: Arc::default(),
            capture: Arc::new(Mutex::new(session)),
        })
    }

    fn new_grim() -> Result<CaptureSession, DesktopError> {
        // Prefer the compositor's xdg-output sizes, shared with layer-shell.
        // hyprctl prints scale with limited precision.
        if let Ok(mut watcher) = kwin::OutputWatcher::connect()
            && let Ok(outputs) = watcher.snapshot()
            && let Ok(monitors) = fallback_monitors_from_outputs(&outputs)
        {
            return Ok(CaptureSession::Plasma(Box::new(Plasma {
                watcher,
                outputs,
                monitors,
                source: OutputCapture::Grim,
            })));
        }
        if hyprland::detected()
            && let Some(monitors) = hyprland::monitors()
        {
            return Ok(CaptureSession::Hyprland(monitors));
        }
        Ok(CaptureSession::Single {
            tool: CaptureTool::Grim,
            bounds: extent(&grim_frame()?),
        })
    }

    fn new_kwin(restore_token: bool) -> Result<CaptureSession, DesktopError> {
        let discovery = kwin::OutputWatcher::connect().and_then(|mut watcher| {
            let outputs = watcher.snapshot()?;
            Ok((watcher, outputs))
        });
        let (watcher, outputs) = match discovery {
            Ok(found) => found,
            Err(error) if kwin_error_is_unavailable(&error) => {
                return Self::kwin_fallback(restore_token, error, None);
            }
            Err(error) => return Err(error),
        };
        let worker = KWinWorker::start(zbus::connection::Builder::session())?;
        match init_kwin_monitors(&worker, &outputs) {
            Ok(monitors) => Ok(CaptureSession::Plasma(Box::new(Plasma {
                watcher,
                outputs,
                monitors,
                source: OutputCapture::KWin(worker),
            }))),
            Err(error) if kwin_error_is_unavailable(&error) => {
                drop(worker);
                Self::kwin_fallback(restore_token, error, Some((watcher, outputs)))
            }
            Err(error) => Err(error),
        }
    }

    fn kwin_fallback(
        restore_token: bool,
        primary: DesktopError,
        discovery: Option<(kwin::OutputWatcher, Vec<LogicalOutput>)>,
    ) -> Result<CaptureSession, DesktopError> {
        // Once the user is asked to choose a source, never silently capture
        // the whole desktop on denial, cancellation or a broken stream.
        match portal::Session::open(restore_token) {
            Ok(session) => return Ok(CaptureSession::Portal(session)),
            Err(DesktopError::Unavailable(_)) => {
                tracing::warn!(kind = "portal_unavailable", "spectacle_fallback");
            }
            Err(error) => return Err(error),
        }
        let failed = |error| {
            DesktopError::Unavailable(format!(
                "{primary}; spectacle fallback also failed: {error}"
            ))
        };
        let tool = CaptureTool::Spectacle;
        if let Some((watcher, outputs)) = discovery {
            let monitors = fallback_monitors_from_outputs(&outputs)?;
            capture_spectacle_region(&monitors, monitor_union(&monitors)?).map_err(failed)?;
            Ok(CaptureSession::Plasma(Box::new(Plasma {
                watcher,
                outputs,
                monitors,
                source: OutputCapture::Spectacle,
            })))
        } else {
            Ok(CaptureSession::Single {
                tool,
                bounds: extent(&spectacle_frame().map_err(failed)?),
            })
        }
    }
}

impl Driver for CaptureDriver {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn supports_bounded_hold(&self) -> bool {
        false
    }

    fn capture_backend(&self) -> Option<&'static str> {
        let tool = match &*self.capture.lock().unwrap() {
            CaptureSession::Single { tool, .. } => *tool,
            CaptureSession::Hyprland(_) => CaptureTool::Grim,
            CaptureSession::Plasma(session) => match session.source {
                OutputCapture::Grim => CaptureTool::Grim,
                OutputCapture::KWin(_) => CaptureTool::KWin,
                OutputCapture::Spectacle => CaptureTool::Spectacle,
            },
            CaptureSession::Portal(_) => CaptureTool::Portal,
        };
        Some(tool.name())
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        match &mut *self.capture.lock().unwrap() {
            CaptureSession::Single { bounds, .. } => Ok(vec![MonitorInfo {
                id: "wayland".into(),
                bounds: *bounds,
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }]),
            CaptureSession::Portal(session) => Ok(vec![session.monitor()?]),
            CaptureSession::Hyprland(monitors) => {
                *monitors = hyprland::monitors().ok_or_else(|| {
                    DesktopError::Unavailable("Hyprland output geometry unavailable".into())
                })?;
                Ok(monitors.iter().map(|m| m.info.clone()).collect())
            }
            CaptureSession::Plasma(session) => {
                session.refresh()?;
                Ok(session.monitors.iter().map(|m| m.info.clone()).collect())
            }
        }
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        match &mut *self.capture.lock().unwrap() {
            CaptureSession::Single {
                tool,
                bounds: current,
            } => {
                let image = if *tool == CaptureTool::Spectacle {
                    spectacle_frame()?
                } else {
                    grim_frame()?
                };
                *current = extent(&image);
                Ok(image)
            }
            CaptureSession::Portal(session) => session.frame(),
            CaptureSession::Hyprland(monitors) => capture_grim_region(monitors, bounds),
            CaptureSession::Plasma(session) => session.capture(bounds),
        }
    }

    fn active_window(
        &self,
        _: &[String],
    ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
        if !hyprland::detected() {
            return Ok(None);
        }
        let session = self.capture.lock().unwrap();
        let monitors = match &*session {
            CaptureSession::Hyprland(monitors) => monitors.as_slice(),
            CaptureSession::Plasma(session) if matches!(session.source, OutputCapture::Grim) => {
                &session.monitors
            }
            CaptureSession::Single {
                tool: CaptureTool::Grim,
                ..
            } => &[],
            _ => return Ok(None),
        };
        Ok(hyprland::active_window(monitors).map(|w| {
            let identity = WindowIdentity::from(&w);
            (w, identity)
        }))
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        Ok(None)
    }
    fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn button(&self, _: MouseButton, _: bool) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn wheel(&self, _: i32) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn key(&self, _: &str, _: bool) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    async fn type_text(&self, _: &str) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        // No physical input monitoring is claimed, so there is nothing to report.
        // An error here would end the whole session, including observation.
        Box::pin(futures::stream::pending())
    }
    fn caps(&self) -> Capabilities {
        WaylandEvidence::default().capabilities(false)
    }
}

#[cfg(test)]
mod tests;

/// Keep the requesting bus connection, portal session and PipeWire consumer
/// together. All desktop clones share this owner. Restoration is opt-in.
mod portal;
