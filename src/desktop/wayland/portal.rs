mod token;

use std::os::fd::OwnedFd;
use std::process::Stdio;
use std::sync::Condvar;

use super::*;
use futures::StreamExt;
use tokio::io::{AsyncRead, AsyncReadExt};
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath};

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const ROOT: &str = "/org/freedesktop/portal/desktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";
const SESSION: &str = "org.freedesktop.portal.Session";
const FRAME_WAIT: Duration = Duration::from_secs(5);
const FRAME_LIMIT: usize = 128 * 1024 * 1024;
type Properties = HashMap<String, OwnedVariant>;

fn failed(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Backend(format!("Wayland ScreenCast: {error}"))
}

fn unavailable(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Unavailable(format!("Wayland ScreenCast: {error}"))
}

async fn signals(bus: &Connection, interface: &str, member: &str) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(SERVICE)
        .interface(interface)
        .member(member)
        .build()?;
    MessageStream::for_match_rule(rule, bus, None).await
}

// Subscribe before the method call so even a synchronous portal response
// is queued. Match its actual request object and the method reply's sender.
async fn request(
    bus: &Connection,
    responses: &mut MessageStream,
    method: &str,
    body: &(impl Serialize + zbus::DynamicType),
) -> Result<Properties, DesktopError> {
    let reply = bus
        .call_method(Some(SERVICE), ROOT, Some(CAST), method, body)
        .await
        .map_err(|e| {
            if method == "CreateSession" {
                unavailable(e)
            } else {
                // Do not surface a portal error body that may echo the token.
                failed(format!("{method} failed"))
            }
        })?;
    let path: OwnedObjectPath = reply.body().deserialize().map_err(failed)?;
    while let Some(response) = responses.next().await {
        let response = response.map_err(failed)?;
        let header = response.header();
        if header.path() != Some(&path) || header.sender() != reply.header().sender() {
            continue;
        }
        let (code, properties): (u32, Properties) =
            response.body().deserialize().map_err(failed)?;
        return match code {
            0 => Ok(properties),
            1 => Err(DesktopError::Cancelled),
            _ => Err(failed(format!("{method} was denied (response {code})"))),
        };
    }
    Err(failed("portal disconnected"))
}

struct Source {
    target: String,
    id: String,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

impl Source {
    fn from_reply(mut reply: Properties) -> Result<Self, DesktopError> {
        let streams = reply
            .remove("streams")
            .ok_or_else(|| failed("missing streams"))?;
        let mut streams: Vec<(u32, Properties)> = streams.try_into().map_err(failed)?;
        if streams.len() != 1 {
            return Err(failed("expected one shared monitor"));
        }
        let (node, mut props) = streams.pop().unwrap();
        if let Some(kind) = props.remove("source_type")
            && u32::try_from(kind).map_err(failed)? != 1
        {
            return Err(failed("expected a monitor source"));
        }
        let serial = props
            .remove("pipewire-serial")
            .map(u64::try_from)
            .transpose()
            .map_err(failed)?;
        let id = props
            .remove("id")
            .map(String::try_from)
            .transpose()
            .map_err(failed)?
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("portal-{node}"));
        let mut pair = |field| {
            props
                .remove(field)
                .map(<(i32, i32)>::try_from)
                .transpose()
                .map_err(failed)
        };
        Ok(Self {
            target: serial
                .map(|s| format!("target-object={s}"))
                .unwrap_or_else(|| format!("path={node}")),
            id,
            position: pair("position")?,
            size: pair("size")?,
        })
    }

    fn monitor(&self, width: u32, height: u32) -> Result<MonitorInfo, DesktopError> {
        // The portal reports logical coordinates. Without the surrounding
        // topology there is no physical offset to infer from this display's
        // scale alone, so use the shared monitor's own pixel space.
        let bounds = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let scale_factor = if let Some((w, h)) = self.size {
            Rect {
                width: w.max(0) as u32,
                height: h.max(0) as u32,
                ..bounds
            }
            .output_scale((width, height))
            .ok_or_else(|| failed("inconsistent shared monitor geometry"))?
        } else {
            1.0
        };
        Ok(MonitorInfo {
            id: self.id.clone(),
            bounds,
            scale_factor,
            primary: true,
            work_area: None,
        })
    }

    fn track(&self) -> Option<(Box<kwin::OutputWatcher>, String)> {
        let position = self.position?;
        let mut watcher = kwin::OutputWatcher::connect().ok()?;
        let outputs = watcher.snapshot().ok()?;
        let mut matching = outputs.iter().filter(|o| {
            let rect = o.logical;
            (rect.x, rect.y) == position
                && self
                    .size
                    .is_none_or(|size| size == (rect.width as i32, rect.height as i32))
        });
        let name = matching.next()?.name.clone();
        matching.next().is_none().then(|| (Box::new(watcher), name))
    }
}

fn tracked_monitor(
    mut outputs: Vec<LogicalOutput>,
    name: &str,
    width: u32,
    height: u32,
) -> Result<MonitorInfo, DesktopError> {
    let selected = outputs
        .iter_mut()
        .find(|o| o.name == name)
        .ok_or_else(|| failed("shared monitor was disconnected"))?;
    selected.native = (width, height);
    selected.scale = selected
        .logical
        .output_scale(selected.native)
        .ok_or_else(|| failed("inconsistent shared monitor geometry"))?;
    let mut info = fallback_monitors_from_outputs(&outputs)?
        .into_iter()
        .find(|o| o.info.id == name)
        .unwrap()
        .info;
    info.primary = true;
    Ok(info)
}

struct Grant {
    bus: Connection,
    path: OwnedObjectPath,
    closed: MessageStream,
    source: Source,
    remote: OwnedFd,
}

async fn authorize(store: &token::TokenStore<'_>) -> Result<Grant, DesktopError> {
    let bus = Connection::session().await.map_err(unavailable)?;
    let mut responses = signals(&bus, "org.freedesktop.portal.Request", "Response")
        .await
        .map_err(unavailable)?;
    let closed = signals(&bus, SESSION, "Closed")
        .await
        .map_err(unavailable)?;
    let token = || Variant::from(format!("deskdive_{}", uuid::Uuid::new_v4().simple()));
    let options = HashMap::from([("handle_token", token()), ("session_handle_token", token())]);
    let mut created = request(&bus, &mut responses, "CreateSession", &options).await?;
    // The portal returns a string here, but subsequent calls require 'o'.
    let value = created
        .remove("session_handle")
        .ok_or_else(|| failed("missing session handle"))?;
    let path =
        OwnedObjectPath::try_from(String::try_from(value).map_err(failed)?).map_err(failed)?;
    let mut options = HashMap::from([
        ("handle_token", token()),
        ("types", Variant::from(1u32)),
        ("multiple", Variant::from(false)),
    ]);
    // Selection tokens are single-use. Consume before sending, including
    // timeout/cancellation, then install only a validated Start replacement.
    if store.select_sources(&mut options).unwrap_or(false) {
        store
            .replace(None)
            .map_err(|_| failed("cannot retire ScreenCast selection"))?;
    }
    request(&bus, &mut responses, "SelectSources", &(&path, options)).await?;
    let options = HashMap::from([("handle_token", token())]);
    let mut result = request(&bus, &mut responses, "Start", &(&path, "", options)).await?;
    let replacement = result
        .remove("restore_token")
        .and_then(|value| String::try_from(value).ok());
    let source = Source::from_reply(result)?;
    if store.replace(replacement).is_err() {
        tracing::warn!("Could not persist ScreenCast selection");
    }
    let reply = bus
        .call_method(
            Some(SERVICE),
            ROOT,
            Some(CAST),
            "OpenPipeWireRemote",
            &(&path, Properties::new()),
        )
        .await
        .map_err(failed)?;
    let remote: zbus::OwnedFd = reply.body().deserialize().map_err(failed)?;
    Ok(Grant {
        bus,
        path,
        closed,
        source,
        remote: remote.into(),
    })
}

struct Frame {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    started_at: Instant,
}

// PNG is self-framing, including across renegotiated PipeWire sizes. Read
// exact chunk lengths instead of scanning compressed pixels for a marker.
async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> Result<Frame, DesktopError> {
    let mut bytes = vec![0; 8];
    input.read_exact(&mut bytes).await.map_err(failed)?;
    let started_at = Instant::now();
    if bytes != b"\x89PNG\r\n\x1a\n" {
        return Err(failed("invalid PNG signature"));
    }
    let (mut width, mut height) = (0, 0);
    loop {
        let mut chunk = [0; 8];
        input.read_exact(&mut chunk).await.map_err(failed)?;
        let length = u32::from_be_bytes(chunk[..4].try_into().unwrap()) as usize;
        let end = bytes
            .len()
            .checked_add(length)
            .and_then(|n| n.checked_add(12))
            .filter(|n| *n <= FRAME_LIMIT)
            .ok_or_else(|| failed("oversized PNG frame"))?;
        let tag = &chunk[4..];
        if (bytes.len() == 8) != (tag == b"IHDR") || (tag == b"IHDR" && length != 13) {
            return Err(failed("invalid PNG header"));
        }
        bytes.extend_from_slice(&chunk);
        let start = bytes.len();
        bytes.resize(end, 0);
        input
            .read_exact(&mut bytes[start..])
            .await
            .map_err(failed)?;
        if tag == b"IHDR" {
            width = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap());
            height = u32::from_be_bytes(bytes[start + 4..start + 8].try_into().unwrap());
            if width == 0
                || height == 0
                || u64::from(width) * u64::from(height) > (FRAME_LIMIT / 4) as u64
            {
                return Err(failed("invalid frame size"));
            }
        }
        if tag == b"IEND" {
            return Ok(Frame {
                bytes,
                width,
                height,
                started_at,
            });
        }
    }
}

struct Latest {
    frame: Mutex<Result<Arc<Frame>, String>>,
    changed: Condvar,
}

impl Latest {
    fn new() -> Self {
        Self {
            frame: Mutex::new(Err("screen sharing has not started".into())),
            changed: Condvar::new(),
        }
    }

    fn publish(&self, frame: Result<Frame, String>) {
        *self.frame.lock().unwrap() = frame.map(Arc::new);
        self.changed.notify_all();
    }

    #[cfg(test)]
    fn next(&self, timeout: Duration) -> Result<Arc<Frame>, DesktopError> {
        self.next_with(None, timeout)
    }

    fn next_after(&self, barrier: Instant, timeout: Duration) -> Result<Arc<Frame>, DesktopError> {
        self.next_with(Some(barrier), timeout)
    }

    fn next_with(
        &self,
        barrier: Option<Instant>,
        timeout: Duration,
    ) -> Result<Arc<Frame>, DesktopError> {
        let current = self.frame.lock().unwrap();
        let before = current.as_ref().map_err(failed)?.clone();
        let (frame, wait) = self
            .changed
            .wait_timeout_while(current, timeout, |frame| {
                frame.as_ref().is_ok_and(|f| {
                    Arc::ptr_eq(f, &before) || barrier.is_some_and(|b| f.started_at < b)
                })
            })
            .unwrap();
        if wait.timed_out() {
            return Err(failed("timed out waiting for a fresh frame"));
        }
        frame.as_ref().cloned().map_err(failed)
    }
}

async fn run(
    latest: &Latest,
    stop: &CancellationToken,
    ready: &mpsc::SyncSender<Result<Source, DesktopError>>,
    restore_token: bool,
) -> Result<(), DesktopError> {
    let dedicated_dir = if restore_token {
        crate::config::default_config_dir()
            .ok_or_else(|| failed("private token directory unavailable"))?
            .join("screencast")
    } else {
        PathBuf::new()
    };
    let store = token::TokenStore::new(restore_token, &dedicated_dir);
    let Grant {
        bus,
        path,
        mut closed,
        source,
        remote,
    } = tokio::time::timeout(CaptureTool::Portal.timeout(), authorize(&store))
        .await
        .map_err(|_| failed("timed out waiting for screen sharing permission"))??;
    // Command duplicates the CLOEXEC remote onto the child's stdin. This
    // avoids changing descriptor flags in the multithreaded parent.
    let mut child = tokio::process::Command::new("gst-launch-1.0")
        .args([
            "-q",
            "pipewiresrc",
            "fd=0",
            &source.target,
            "keepalive-time=250",
            "!",
            "videorate",
            "drop-only=true",
            "max-rate=8",
            "!",
            "videoconvert",
            "!",
            // PipeWire can send variable-rate buffers without durations.
            // A concrete output rate lets videorate compute their duration
            // instead of aborting on GNOME's 0/1 framerate.
            "video/x-raw,format=RGB,framerate=8/1",
            "!",
            "pngenc",
            "compression-level=1",
            "!",
            "fdsink",
            "fd=1",
            "sync=false",
        ])
        .stdin(Stdio::from(remote))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let mut input = child.stdout.take().unwrap();
    let result = tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(()),
        _ = async {
            while let Some(Ok(message)) = closed.next().await {
                if message.header().path() == Some(&path) { break; }
            }
        } => Err(failed("screen sharing ended")),
        result = async {
            let mut first = Some(source);
            loop {
                let frame = tokio::time::timeout(FRAME_WAIT, read_frame(&mut input)).await
                    .map_err(|_| failed("PipeWire stream timed out"))??;
                latest.publish(Ok(frame));
                if let Some(source) = first.take() {
                    ready.send(Ok(source)).map_err(|_| DesktopError::Cancelled)?;
                }
            }
        } => result,
    };
    latest.publish(Err(match &result {
        Err(error) => error.to_string(),
        Ok(()) => "screen sharing ended".into(),
    }));
    let _ = child.kill().await;
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        bus.call_method(Some(SERVICE), &path, Some(SESSION), "Close", &()),
    )
    .await;
    result
}

pub(super) struct Session {
    source: Source,
    tracked: Option<(Box<kwin::OutputWatcher>, String)>,
    latest: Arc<Latest>,
    stop: CancellationToken,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Session {
    pub(super) fn open(restore_token: bool) -> Result<Self, DesktopError> {
        // Detect missing runtime plugins before asking the user to share.
        let probe = output_within(
            std::process::Command::new("gst-inspect-1.0").arg("pipewiresrc"),
            FRAME_WAIT,
        );
        if !probe.is_ok_and(|result| {
            result.status.success()
                && String::from_utf8_lossy(&result.stdout).contains("keepalive-time")
        }) {
            return Err(unavailable(CaptureTool::Portal.install_hint()));
        }
        let latest = Arc::new(Latest::new());
        let shared = latest.clone();
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let (ready, started) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("deskdive-screencast".into())
            .spawn(move || {
                let result = capture_runtime()
                    .and_then(|rt| rt.block_on(run(&shared, &cancel, &ready, restore_token)));
                if let Err(error) = result {
                    let _ = ready.try_send(Err(error));
                }
            })
            .map_err(failed)?;
        let source = started.recv().map_err(failed)??;
        Ok(Self {
            tracked: source.track(),
            source,
            latest,
            stop,
            worker: Some(worker),
        })
    }

    pub(super) fn monitor(&mut self) -> Result<MonitorInfo, DesktopError> {
        let (width, height) = {
            let latest = self.latest.frame.lock().unwrap();
            let frame = latest.as_ref().map_err(failed)?;
            (frame.width, frame.height)
        };
        if let Some((watcher, name)) = &mut self.tracked {
            tracked_monitor(watcher.snapshot()?, name, width, height)
        } else {
            self.source.monitor(width, height)
        }
    }

    pub(super) fn frame(&self) -> Result<RgbaImage, DesktopError> {
        let barrier = Instant::now();
        decode_png(&self.latest.next_after(barrier, FRAME_WAIT)?.bytes)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(value: u8) -> Vec<u8> {
        let image = RgbaImage::from_pixel(4, 2, image::Rgba([value, 0, 0, 255]));
        let mut buffer = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut buffer, image::ImageFormat::Png)
            .unwrap();
        buffer.into_inner()
    }

    #[tokio::test]
    async fn frame_boundaries_and_malformed_headers() {
        let first = image(3);
        let second = image(4);
        let bytes = [first.as_slice(), second.as_slice()].concat();
        let mut input = bytes.as_slice();
        assert_eq!(read_frame(&mut input).await.unwrap().bytes, first);
        assert_eq!(read_frame(&mut input).await.unwrap().bytes, second);
        assert!(read_frame(&mut input).await.is_err());
        for bad in [
            [&first[..33], b"\0\0\0\0IHDR\0\0\0\0"].concat(),
            [&first[..33], b"\xff\xff\xff\xffIDAT"].concat(),
            first[..first.len() - 1].to_vec(),
        ] {
            assert!(read_frame(&mut bad.as_slice()).await.is_err());
        }
    }

    #[tokio::test]
    async fn timeout_and_revocation_do_not_return_cached_pixels() {
        let latest = Latest::new();
        latest.publish(Ok(read_frame(&mut image(5).as_slice()).await.unwrap()));
        assert!(latest.next(Duration::from_millis(5)).is_err());
        latest.publish(Err("revoked".into()));
        assert!(
            latest
                .next(Duration::ZERO)
                .err()
                .unwrap()
                .to_string()
                .contains("revoked")
        );
    }

    #[tokio::test]
    async fn pre_barrier_frame_is_skipped_until_post_barrier_frame_arrives() {
        let latest = Arc::new(Latest::new());
        let mut old = read_frame(&mut image(7).as_slice()).await.unwrap();
        let now = Instant::now();
        old.started_at = now - Duration::from_millis(50);
        latest.publish(Ok(old));
        let barrier = now;
        let pre_hide_in_flight = Frame {
            started_at: now - Duration::from_millis(10),
            ..read_frame(&mut image(8).as_slice()).await.unwrap()
        };
        let shared = latest.clone();
        let waiter =
            tokio::task::spawn_blocking(move || shared.next_after(barrier, Duration::from_secs(2)));
        tokio::time::sleep(Duration::from_millis(20)).await;
        latest.publish(Ok(pre_hide_in_flight));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let clean = Frame {
            started_at: barrier + Duration::from_millis(5),
            ..read_frame(&mut image(9).as_slice()).await.unwrap()
        };
        latest.publish(Ok(clean));
        let picked = waiter.await.unwrap().unwrap();
        let img = decode_png(&picked.bytes).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [9, 0, 0, 255]);
    }

    #[test]
    fn untracked_portal_source_uses_both_axes_for_fractional_scale() {
        let source = Source {
            id: "share".into(),
            target: "path=42".into(),
            position: None,
            size: Some((2133, 1200)),
        };
        let monitor = source.monitor(2560, 1440).unwrap();
        assert_eq!(monitor.scale_factor, 1.2);
        assert_eq!(monitor.virtual_origin(), (0, 0));
    }

    #[test]
    fn selected_portal_source_tracks_scale_without_scaling_its_own_offset() {
        let mut outputs = vec![
            LogicalOutput {
                name: "left".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                native: (3840, 2160),
                scale: 2.0,
            },
            LogicalOutput {
                name: "right".into(),
                logical: Rect {
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                native: (1920, 1080),
                scale: 1.0,
            },
        ];
        let right = tracked_monitor(outputs.clone(), "right", 1920, 1080).unwrap();
        assert_eq!(right.bounds.x, 3840);
        assert_eq!(right.scale_factor, 1.0);
        outputs[1].logical.width = 1280;
        outputs[1].logical.height = 720;
        let right = tracked_monitor(outputs.clone(), "right", 1920, 1080).unwrap();
        assert_eq!(right.bounds.x, 3840);
        assert_eq!(right.scale_factor, 1.5);
        outputs.pop();
        assert!(tracked_monitor(outputs, "right", 1920, 1080).is_err());
    }

    // Exercise the actual D-Bus signatures and UNIX_FD handoff on a private
    // bus. A passthrough process substitutes for the PipeWire decoder.
    #[tokio::test]
    async fn portal_roundtrip() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;
        const CHILD: &str = "DESKDIVE_TEST_PRIVATE_PORTAL";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            for (name, script) in [
                ("gst-inspect-1.0", "echo keepalive-time"),
                (
                    "gst-launch-1.0",
                    r#"test "$3" = fd=0 && test "$4" = target-object=777 || exit 1
case "$*" in
    *video/x-raw,format=RGB,framerate=8/1*) exec /bin/cat ;;
    *) exit 1 ;;
esac"#,
                ),
            ] {
                let file = dir.path().join(name);
                std::fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            // Isolate the mock from host service activation and local bus policies.
            let config = dir.path().join("session.conf");
            std::fs::write(
                &config,
                r#"<busconfig>
                    <type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>
                    <policy context="default">
                        <allow send_destination="*"/><allow receive_sender="*"/>
                        <allow own="org.freedesktop.portal.Desktop"/>
                    </policy>
                </busconfig>"#,
            )
            .unwrap();
            for scenario in ["ephemeral", "restore", "reject"] {
                let status = std::process::Command::new("dbus-run-session")
                    .arg(format!("--config-file={}", config.display()))
                    .arg("--")
                    .arg(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "desktop::wayland::portal::tests::portal_roundtrip",
                        "--test-threads=1",
                        "-q",
                    ])
                    .env(CHILD, scenario)
                    .env("HOME", dir.path().join(scenario))
                    .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                    .env("XDG_CURRENT_DESKTOP", "GNOME")
                    .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
                    .env_remove("SWAYSOCK")
                    .status();
                if status
                    .as_ref()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return;
                }
                assert!(status.unwrap().success());
            }
            return;
        }

        let scenario = std::env::var(CHILD).unwrap();
        let enabled = scenario != "ephemeral";
        let reject = scenario == "reject";
        let dir = crate::config::default_config_dir()
            .unwrap()
            .join("screencast");
        let store = token::TokenStore::new(enabled, &dir);
        if enabled {
            store.replace(Some("original".into())).unwrap();
        }
        let bus = Connection::session().await.unwrap();
        let mut messages = MessageStream::from(&bus);
        bus.request_name(SERVICE).await.unwrap();
        let (socket, pipe) = UnixStream::pair().unwrap();
        pipe.set_nonblocking(true).unwrap();
        let mut pipe = tokio::net::UnixStream::from_std(pipe).unwrap();
        let requested = AtomicBool::new(false);
        let client = tokio::task::spawn_blocking(move || {
            WaylandDesktop::with_settings(&crate::config::ControlSettings {
                wayland_restore_token: enabled,
                ..Default::default()
            })
        });
        let session = "/org/freedesktop/portal/desktop/session/test";
        let server = async {
            for method in [
                "CreateSession",
                "SelectSources",
                "Start",
                "OpenPipeWireRemote",
                "Close",
            ] {
                let request = loop {
                    let msg = messages.next().await.unwrap().unwrap();
                    if msg.header().message_type() == zbus::message::Type::MethodCall {
                        break msg;
                    }
                };
                let header = request.header();
                assert_eq!(header.member().unwrap().as_str(), method);
                let mut response = HashMap::new();
                match method {
                    "CreateSession" => {
                        assert!(requested.load(Ordering::SeqCst), "premature screen chooser");
                        let options: Properties = request.body().deserialize().unwrap();
                        assert!(options.contains_key("session_handle_token"));
                        response.insert("session_handle", Variant::from(session));
                    }
                    "SelectSources" => {
                        let (path, options): (OwnedObjectPath, Properties) =
                            request.body().deserialize().unwrap();
                        assert_eq!(path.as_str(), session);
                        assert_eq!(u32::try_from(&options["types"]).unwrap(), 1);
                        assert!(!bool::try_from(&options["multiple"]).unwrap());
                        assert_eq!(options.contains_key("persist_mode"), enabled);
                        assert_eq!(options.contains_key("restore_token"), enabled);
                        if enabled {
                            assert_eq!(
                                <&str>::try_from(&options["restore_token"]).unwrap(),
                                "original"
                            );
                            assert_eq!(u32::try_from(&options["persist_mode"]).unwrap(), 2);
                        }
                    }
                    "Start" => {
                        let (_, _, _): (OwnedObjectPath, String, Properties) =
                            request.body().deserialize().unwrap();
                        let properties = HashMap::from([
                            ("pipewire-serial", Variant::from(777u64)),
                            ("size", Variant::from((2i32, 1i32))),
                            ("source_type", Variant::from(1u32)),
                        ]);
                        response.insert("streams", Variant::from(vec![(42u32, properties)]));
                        response.insert("restore_token", Variant::from("replacement"));
                    }
                    "OpenPipeWireRemote" => {
                        let (_, _): (OwnedObjectPath, Properties) =
                            request.body().deserialize().unwrap();
                        bus.reply(&header, &Fd::from(socket.as_fd())).await.unwrap();
                        continue;
                    }
                    "Close" => {
                        assert_eq!(header.path().unwrap().as_str(), session);
                        bus.reply(&header, &()).await.unwrap();
                        break;
                    }
                    _ => unreachable!(),
                }
                // Send the response before the method return, on purpose.
                let path = zbus::ObjectPath::try_from(format!("{ROOT}/request/{method}")).unwrap();
                bus.emit_signal(
                    header.sender(),
                    &path,
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(
                        if reject && method == "Start" {
                            2u32
                        } else {
                            0u32
                        },
                        response,
                    ),
                )
                .await
                .unwrap();
                bus.reply(&header, &path).await.unwrap();
                if reject && method == "Start" {
                    break;
                }
            }
        };
        let feed = async {
            for value in (1..=255).cycle() {
                if pipe.write_all(&image(value)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let observe = async {
            let desktop = client.await.unwrap().unwrap();
            assert_eq!(desktop.capture_backend(), Some(CaptureTool::Portal.name()));
            assert_eq!(
                desktop.capabilities(),
                WaylandEvidence::default().capabilities(false)
            );
            requested.store(true, Ordering::SeqCst);
            let first = desktop.observe(CaptureRequest::default()).await;
            if reject {
                assert!(first.is_err());
                assert!(store.load().unwrap().is_none());
                return;
            }
            let first = first.unwrap();
            if enabled {
                let mut options = HashMap::new();
                assert!(store.select_sources(&mut options).unwrap());
                assert!(options["restore_token"] == Variant::from("replacement"));
            } else {
                assert!(!dir.exists());
            }
            let second = desktop
                .clone()
                .observe_passive(CaptureRequest::default())
                .await
                .unwrap();
            assert_eq!(first.monitors[0].scale_factor, 2.0);
            assert_eq!(second.observation_id, 0);
            assert_eq!(first.monitors, second.monitors);
            assert_ne!(first.frame, second.frame);
            tokio::task::spawn_blocking(move || drop(desktop))
                .await
                .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(8), async {
            tokio::select! {
                _ = async {tokio::join!(server, observe);} => (),
                _ = feed => panic!("consumer stopped"),
            }
        })
        .await
        .unwrap();
    }
}
