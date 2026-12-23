//! Independent X11 recording. The root image includes mapped HUD windows.
//! Never hide them or change the observation backend's exclusion policy.

use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use tokio::sync::watch;
use x11rb::{
    connection::Connection,
    protocol::{randr::ConnectionExt as _, xproto::ConnectionExt as _},
};

use super::{
    ActiveRecordingSession, RecordingBackend, RecordingError, RecordingErrorCode as Code,
    RecordingOutcome, RecordingStartRequest, RecordingState as State, RecordingStatus,
    audio::{AudioMixer, MIX_RATE_HZ, timestamp_ns},
};
use crate::{audio::AudioTap, config::RecordingSettings, desktop::Rect};

type Result<T> = std::result::Result<T, RecordingError>;
const ENCODER: &str = "FFmpeg X11 / libx264 (software)";

#[derive(Default)]
pub struct LinuxRecorder;

fn unavailable(e: impl ToString) -> RecordingError {
    RecordingError::new(Code::Unavailable, e.to_string())
}

fn failed(e: impl ToString) -> RecordingError {
    RecordingError::new(Code::EncoderFailed, e.to_string())
}

fn ffmpeg() -> Result<PathBuf> {
    env::var_os("PATH")
        .iter()
        .filter(|paths| !paths.is_empty())
        .flat_map(env::split_paths)
        .map(|dir| dir.join("ffmpeg"))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .ok_or_else(|| {
            RecordingError::new(
                Code::NoFfmpeg,
                "Install system ffmpeg and make it executable on PATH to record on Linux",
            )
        })
}

fn display(settings: &RecordingSettings) -> Result<String> {
    if !settings.include_hud {
        return Err(RecordingError::new(
            Code::CleanUnsupported,
            "Linux desktop capture cannot reliably exclude the DeskDive HUD",
        ));
    }
    if env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || env::var("XDG_SESSION_TYPE").is_ok_and(|v| v.eq_ignore_ascii_case("wayland"))
    {
        return Err(unavailable(
            "Wayland recording requires a compositor-approved capture source",
        ));
    }
    env::var("DISPLAY")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| unavailable("Recording requires an X11 DISPLAY"))
}

// Match X11Desktop's RandR atom names and root fallback without initializing
// input monitoring, a capture pool or a second DesktopBackend.
fn bounds(display: &str, id: Option<&str>) -> Result<Rect> {
    let (conn, screen) = x11rb::connect(Some(display)).map_err(unavailable)?;
    let root = conn.setup().roots[screen].root;
    let geometry = conn
        .get_geometry(root)
        .map_err(unavailable)?
        .reply()
        .map_err(unavailable)?;
    let full = Rect {
        x: 0,
        y: 0,
        width: geometry.width.into(),
        height: geometry.height.into(),
    };
    let Some(id) = id else { return Ok(full) };
    if let Ok(request) = conn.randr_get_monitors(root, true)
        && let Ok(reply) = request.reply()
        && !reply.monitors.is_empty()
    {
        for m in reply.monitors {
            let name = conn
                .get_atom_name(m.name)
                .map_err(unavailable)?
                .reply()
                .map_err(unavailable)?
                .name;
            if name == id.as_bytes() {
                if m.x < 0
                    || m.y < 0
                    || m.width == 0
                    || m.height == 0
                    || m.x as u32 + u32::from(m.width) > full.width
                    || m.y as u32 + u32::from(m.height) > full.height
                {
                    return Err(unavailable("X11 monitor is outside the root window"));
                }
                return Ok(Rect {
                    x: m.x.into(),
                    y: m.y.into(),
                    width: m.width.into(),
                    height: m.height.into(),
                });
            }
        }
    } else if id == root.to_string() {
        return Ok(full);
    }
    Err(unavailable(format!("Unknown X11 monitor {id}")))
}

fn command(binary: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.args(["-hide_banner", "-nostats", "-loglevel", "error", "-n"])
        .stdout(Stdio::null());
    cmd
}

fn video_command(binary: &Path, display: &str, area: Rect, path: &Path) -> Command {
    let mut cmd = command(binary);
    cmd.args([
        "-progress",
        "pipe:1",
        "-f",
        concat!("x11", "grab"),
        "-framerate",
        "30",
        "-video_size",
    ])
    .arg(format!("{}x{}", area.width, area.height))
    .arg("-i")
    .arg(format!("{display}+{},{}", area.x, area.y))
    .args([
        "-an",
        "-vf",
        "pad=ceil(iw/2)*2:ceil(ih/2)*2",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-tune",
        "zerolatency",
        "-f",
        "mp4",
    ])
    .arg(path);
    cmd
}

fn has_frame(line: &str) -> bool {
    line.strip_prefix("frame=")
        .is_some_and(|n| n.trim().parse::<u64>().is_ok_and(|n| n > 0))
}

// A stalled encoder must neither block the controller's stop nor outlive it.
// Use a socket as stdin so PCM writes have a deadline without an extra thread.
struct Process {
    child: Child,
    input: Option<UnixStream>,
    errors: UnixStream,
    progress: Option<UnixStream>,
}

impl Process {
    fn spawn(mut cmd: Command) -> Result<Self> {
        let (input, reader) = UnixStream::pair().map_err(failed)?;
        input
            .set_write_timeout(Some(Duration::from_secs(1)))
            .map_err(failed)?;
        let (errors, log) = UnixStream::pair().map_err(failed)?;
        log.set_nonblocking(true).map_err(failed)?;
        errors.set_nonblocking(true).map_err(failed)?;
        let child = cmd
            .stdin(OwnedFd::from(reader))
            .stderr(OwnedFd::from(log))
            .spawn()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => {
                    RecordingError::new(Code::NoFfmpeg, "ffmpeg was not found on PATH")
                }
                _ => unavailable(e),
            })?;
        Ok(Self {
            child,
            input: Some(input),
            errors,
            progress: None,
        })
    }

    fn spawn_video(mut cmd: Command) -> Result<Self> {
        let (output, writer) = UnixStream::pair().map_err(failed)?;
        output.set_nonblocking(true).map_err(failed)?;
        cmd.stdout(OwnedFd::from(writer));
        let mut video = Self::spawn(cmd)?;

        // The MP4 header can precede the first encoded frame.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut progress = BufReader::new(output);
        let mut line = String::new();
        loop {
            video.poll(false)?;
            if Instant::now() >= deadline {
                return Err(failed(
                    "ffmpeg did not report the first X11 frame within 5 s",
                ));
            }
            match progress.read_line(&mut line) {
                Ok(0) => return Err(failed("ffmpeg closed progress before the first X11 frame")),
                Ok(_) if has_frame(&line) => break,
                Ok(_) => line.clear(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(failed(e)),
            }
        }
        video.progress = Some(progress.into_inner());
        Ok(video)
    }

    fn poll(&mut self, finishing: bool) -> Result<bool> {
        // Keep draining progress during capture and finalization.
        if let Some(progress) = &mut self.progress
            && let Err(e) = io::copy(progress, &mut io::sink())
            && e.kind() != io::ErrorKind::WouldBlock
        {
            return Err(failed(e));
        }
        let Some(exit) = self.child.try_wait().map_err(failed)? else {
            return Ok(false);
        };
        if finishing && exit.success() {
            return Ok(true);
        }
        let mut bytes = [0; 2048];
        let n = self.errors.read(&mut bytes).unwrap_or_default();
        Err(failed(format!(
            "ffmpeg exited ({exit}) {}",
            String::from_utf8_lossy(&bytes[..n]).trim()
        )))
    }

    fn finish(mut self, quit: bool) -> Result<()> {
        if quit && let Some(input) = &mut self.input {
            let _ = input.write_all(b"q\n").and_then(|()| input.flush());
        } else {
            // The raw PCM encoder needs EOF to finish.
            self.input = None;
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        while !self.poll(true)? {
            if Instant::now() >= deadline {
                return Err(failed("ffmpeg finalization timed out"));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// FFmpeg fixes the streams at startup. Open AAC only for the first actual
// packet, then copy the compressed tracks with their relative start times.
struct Sound {
    encoder: Option<Process>,
    first_sample: u64,
    audio: PathBuf,
    movie: PathBuf,
}

impl Sound {
    fn start(binary: &Path, video: &Path, first_sample: u64) -> Result<Self> {
        let id = uuid::Uuid::new_v4();
        let audio = video.with_extension(format!("{id}.m4a"));
        let movie = video.with_extension(format!("{id}.mp4"));
        let mut cmd = command(binary);
        cmd.args([
            "-f", "s16le", "-ar", "48000", "-ac", "1", "-i", "pipe:0", "-c:a", "aac", "-b:a", "96k",
        ])
        .arg(&audio);
        Ok(Self {
            encoder: Some(Process::spawn(cmd)?),
            first_sample,
            audio,
            movie,
        })
    }

    fn write(&mut self, samples: &[i16]) -> Result<()> {
        let encoder = self.encoder.as_mut().unwrap();
        encoder.poll(false)?;
        let mut bytes = [0; 1920]; // AudioMixer emits at most 20 ms.
        for (pair, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
            *pair = sample.to_le_bytes();
        }
        encoder
            .input
            .as_mut()
            .unwrap()
            .write_all(&bytes[..samples.len() * 2])
            .map_err(failed)
    }

    fn mux(mut self, binary: &Path, video: &Path) -> Result<()> {
        self.encoder.take().unwrap().finish(false)?;
        let mut cmd = command(binary);
        cmd.arg("-i")
            .arg(video)
            .arg("-itsoffset")
            .arg(format!(
                "{:.6}",
                self.first_sample as f64 / f64::from(MIX_RATE_HZ)
            ))
            .arg("-i")
            .arg(&self.audio)
            .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"])
            .arg(&self.movie);
        Process::spawn(cmd)?.finish(false)?;
        fs::rename(&self.movie, video).map_err(failed)
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        drop(self.encoder.take());
        let _ = fs::remove_file(&self.audio);
        let _ = fs::remove_file(&self.movie);
    }
}

struct Session {
    stop: mpsc::Sender<()>,
    worker: thread::JoinHandle<Result<RecordingOutcome>>,
}

impl ActiveRecordingSession for Session {
    fn stop(self: Box<Self>) -> Result<RecordingOutcome> {
        let _ = self.stop.send(());
        self.worker
            .join()
            .map_err(|_| failed("X11 recording thread stopped"))?
    }
}

impl RecordingBackend for LinuxRecorder {
    fn probe(&self, settings: &RecordingSettings) -> Result<String> {
        ffmpeg()?;
        display(settings)?;
        Ok(ENCODER.into())
    }

    fn start(
        &self,
        req: RecordingStartRequest,
        temp_path: PathBuf,
        tap: Option<Arc<AudioTap>>,
        status: watch::Sender<RecordingStatus>,
    ) -> Result<Box<dyn ActiveRecordingSession>> {
        let binary = ffmpeg()?;
        let display = display(&req.settings)?;
        let area = bounds(&display, req.monitor_id.as_deref())?;
        Self::start_on_display(binary, &display, area, temp_path, tap, status)
    }
}

impl LinuxRecorder {
    fn start_on_display(
        binary: PathBuf,
        display: &str,
        area: Rect,
        temp_path: PathBuf,
        tap: Option<Arc<AudioTap>>,
        status: watch::Sender<RecordingStatus>,
    ) -> Result<Box<dyn ActiveRecordingSession>> {
        let path = std::path::absolute(temp_path).map_err(failed)?;
        if path.try_exists().map_err(failed)? {
            return Err(RecordingError::new(
                Code::IoError,
                "Recording destination already exists",
            ));
        }
        let mut video = Process::spawn_video(video_command(&binary, display, area, &path))?;
        let started = Instant::now();
        let mut mixer = tap
            .as_deref()
            .map(|t| AudioMixer::subscribe(t, timestamp_ns()));
        let (stop, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("recording-x11".into())
            .spawn(move || {
                let mut sound: Option<Sound> = None;
                let result = loop {
                    let stopping = !matches!(
                        rx.recv_timeout(Duration::from_millis(20)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) || status.borrow().state == State::Stopping;
                    if let Err(e) = video.poll(false) {
                        break Err(e);
                    }
                    if let Some(mixer) = &mut mixer {
                        let mut result = Ok(());
                        let now = timestamp_ns();
                        let end = if stopping {
                            now
                        } else {
                            now.saturating_sub(50_000_000)
                        };
                        mixer.drain(end, false, |start, pcm| {
                            if result.is_err() {
                                return;
                            }
                            if let Some(audio) = &mut sound {
                                result = audio.write(pcm);
                            } else {
                                result =
                                    Sound::start(&binary, &path, start).and_then(|mut audio| {
                                        audio.write(pcm)?;
                                        sound = Some(audio);
                                        status.send_modify(|s| s.has_audio = true);
                                        Ok(())
                                    });
                            }
                        });
                        if result.is_err() {
                            break result;
                        }
                    }
                    if stopping {
                        break Ok(());
                    }
                };
                let elapsed_secs = started.elapsed().as_secs();
                result.and(video.finish(true)).inspect_err(|error| {
                    status.send_modify(|s| {
                        s.error_code = Some(error.code);
                        s.error_detail = Some(error.detail.clone());
                    })
                })?;
                let has_audio = sound.is_some_and(|audio| {
                    audio
                        .mux(&binary, &path)
                        .inspect_err(|error| {
                            tracing::warn!(kind = ?error.code, "audio_mux_failed");
                            status.send_modify(|s| s.has_audio = false);
                        })
                        .is_ok()
                });
                Ok(RecordingOutcome {
                    file: path,
                    elapsed_secs,
                    has_audio,
                    encoder: ENCODER.into(),
                })
            })
            .map_err(unavailable)?;
        Ok(Box::new(Session { stop, worker }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_size_origin_and_destination_are_separate_arguments() {
        let path = Path::new("/tmp/a movie with $ and ;.part.mp4");
        let area = Rect {
            x: 1920,
            y: 120,
            width: 1280,
            height: 720,
        };
        let cmd = video_command(Path::new("ffmpeg"), ":98.0", area, path);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.windows(2).any(|a| a == ["-f", concat!("x11", "grab")]));
        assert!(args.windows(2).any(|a| a == ["-video_size", "1280x720"]));
        assert!(args.windows(2).any(|a| a == ["-i", ":98.0+1920,120"]));
        assert!(!args.contains(&"-probesize"));
        assert!(args.windows(2).any(|a| a == ["-preset", "ultrafast"]));
        assert!(args.windows(2).any(|a| a == ["-tune", "zerolatency"]));
        assert!(args.windows(2).any(|a| a == ["-progress", "pipe:1"]));
        assert_eq!(args.last().copied(), path.to_str());
    }

    #[test]
    fn only_positive_progress_frame_counts_signal_readiness() {
        assert!(has_frame("frame=1"));
        assert!(has_frame("frame= 12\n"));
        for line in ["frame=0", "frame=-1", "frame=", "frame=1x", "fps=30", "bad"] {
            assert!(!has_frame(line), "{line}");
        }
    }

    #[test]
    fn failed_encoder_is_reported_and_abandoned_child_is_reaped() {
        let error = Process::spawn(Command::new("false"))
            .unwrap()
            .finish(false)
            .unwrap_err();
        assert_eq!(error.code, Code::EncoderFailed);
        let mut stalled = Command::new("sleep");
        stalled.arg("30");
        let process = Process::spawn(stalled).unwrap();
        let pid = process.child.id();
        drop(process);
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    struct Xvfb(Child);

    impl Drop for Xvfb {
        fn drop(&mut self) {
            // Give Xvfb a chance to remove its socket and lock before SIGKILL.
            let _ = Command::new("kill")
                .args(["-TERM", &self.0.id().to_string()])
                .status();
            for _ in 0..50 {
                if let Ok(Some(_)) = self.0.try_wait() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn start_xvfb() -> Option<(Xvfb, String)> {
        let number = (1000 + std::process::id() % 30_000..60_000)
            .find(|n| {
                !Path::new(&format!("/tmp/.X{n}-lock")).exists()
                    && !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists()
            })
            .unwrap();
        let display = format!(":{number}");
        let (ready, writer) = UnixStream::pair().unwrap();
        ready
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let server = Command::new("Xvfb")
            .arg(&display)
            .args(["-displayfd", "1", "-noreset", "-nolisten", "tcp"])
            .args(["-screen", "0", "1280x720x24"])
            .stdout(OwnedFd::from(writer))
            .spawn();
        let server = match server {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            other => Xvfb(other.unwrap()),
        };
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), number.to_string());
        Some((server, display))
    }

    #[test]
    fn xvfb_short_clips_keep_their_duration() {
        let Ok(binary) = ffmpeg() else { return };
        if Command::new("ffprobe")
            .arg("-version")
            .output()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            return;
        }
        let Some((_server, display)) = start_xvfb() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        for with_audio in [false, true] {
            let tap = with_audio.then(AudioTap::new);
            let session = LinuxRecorder::start_on_display(
                binary.clone(),
                &display,
                bounds(&display, None).unwrap(),
                dir.path().join(format!("clip-{with_audio}.mp4")),
                tap.clone(),
                watch::channel(RecordingStatus::default()).0,
            )
            .unwrap();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                if let Some(tap) = &tap {
                    let now = timestamp_ns();
                    tap.try_push_mic(now, &[1000; 320]);
                    tap.try_push_playback(now, &[2000; 480]);
                }
                thread::sleep(Duration::from_millis(20));
            }
            let outcome = session.stop().unwrap();
            assert_eq!(outcome.has_audio, with_audio);
            let probe = Command::new("ffprobe")
                .args(["-v", "error", "-count_frames", "-of", "json"])
                .args(["-show_entries", "stream=codec_name,duration,nb_read_frames"])
                .arg(outcome.file)
                .output()
                .unwrap();
            assert!(
                probe.status.success(),
                "{}",
                String::from_utf8_lossy(&probe.stderr)
            );
            let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let streams = info["streams"].as_array().unwrap();
            assert_eq!(streams.len(), 1 + usize::from(with_audio));
            assert_eq!(streams[0]["codec_name"], "h264");
            let duration = |i: usize| {
                streams[i]["duration"]
                    .as_str()
                    .unwrap()
                    .parse::<f64>()
                    .unwrap()
            };
            let video = duration(0);
            let frames: u64 = streams[0]["nb_read_frames"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            // Require 1.4 s of decoded frames at 30 fps as well as stream duration.
            assert!(video >= 1.4 && frames >= 42, "{info}");
            if with_audio {
                assert_eq!(streams[1]["codec_name"], "aac");
                assert!((video - duration(1)).abs() <= 0.4, "{info}");
            }
        }
    }
}
