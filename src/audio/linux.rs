use std::{
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Mutex,
    time::Duration,
};

use futures::{FutureExt, future::Shared};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    task::AbortHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::recording::audio::timestamp_ns;

pub struct LinuxAudio {
    arecord: PathBuf,
    aplay: PathBuf,
    output: Mutex<Output>,
    tap: Option<Arc<AudioTap>>,
}

#[derive(Default)]
struct Output {
    generation: u64,
    current: Option<Arc<Session>>,
}

/// A contiguous burst of audio shares a single aplay process. Cancellation
/// never waits behind the data channel, even when the child's pipe is full.
struct Session {
    tx: mpsc::Sender<Pcm>,
    stop: CancellationToken,
    worker: AbortHandle,
    completion: Shared<BoxFuture<'static, Result<(), String>>>,
}

impl Default for LinuxAudio {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxAudio {
    pub fn new() -> Self {
        Self::with_programs("arecord", "aplay")
    }

    pub fn with_tap(tap: Option<Arc<AudioTap>>) -> Self {
        let mut audio = Self::new();
        audio.tap = tap;
        audio
    }

    /// Supply executable paths without changing PATH or invoking a shell.
    pub fn with_programs(arecord: impl Into<PathBuf>, aplay: impl Into<PathBuf>) -> Self {
        Self {
            arecord: arecord.into(),
            aplay: aplay.into(),
            output: Mutex::default(),
            tap: None,
        }
    }

    async fn finish(&self, session: Arc<Session>) -> Result<(), AudioError> {
        let result = session.completion.clone().await;
        let mut output = self.output.lock().unwrap();
        if output
            .current
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, &session))
        {
            output.current = None;
        }
        result.map_err(AudioError::Playback)
    }
}

impl Drop for LinuxAudio {
    fn drop(&mut self) {
        if let Some(session) = &self.output.get_mut().unwrap().current {
            session.stop.cancel();
        }
    }
}

impl AudioBackend for LinuxAudio {
    fn playback_precision(&self) -> PlaybackPrecision {
        // aplay exposes pipe writes and process lifetime, but no keyed cursor.
        PlaybackPrecision::Unknown
    }

    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let program = self.arecord.clone();
        let tap = self.tap.clone();
        tokio::spawn(async move {
            if let Err(error) = capture(&program, &tx, tap.as_deref()).await {
                let _ = tx.send(Err(error)).await;
            }
        });
        capture_stream(rx)
    }

    fn play_24k(&self, mut pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        let generation = self.output.lock().unwrap().generation;
        Box::pin(async move {
            while !pcm.is_empty() {
                let session = {
                    let mut output = self.output.lock().unwrap();
                    if generation != output.generation {
                        return Ok(());
                    }
                    let Some(active) = &output.current else {
                        output.current = Some(Arc::new(Session::start(
                            &self.aplay,
                            pcm,
                            self.tap.clone(),
                        )?));
                        return Ok(());
                    };
                    active.clone()
                };
                if !session.stop.is_cancelled() {
                    match session.tx.send(pcm).await {
                        Ok(()) => return Ok(()),
                        Err(error) => pcm = error.0,
                    }
                }
                // EOF was already sent. Wait for the device to drain before
                // opening a new process, unless a flush invalidated this frame.
                self.finish(session).await?;
            }
            Ok(())
        })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            let session = {
                let mut output = self.output.lock().unwrap();
                output.generation += 1;
                let Some(active) = &output.current else {
                    return Ok(());
                };
                active.stop.cancel();
                active.clone()
            };
            self.finish(session).await
        })
    }

    fn is_playing(&self) -> bool {
        self.output
            .lock()
            .unwrap()
            .current
            .as_ref()
            .is_some_and(|s| !s.worker.is_finished())
    }
}

fn command(program: &Path, rate: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(["-f", "S16_LE", "-r", rate, "-c", "1", "-t", "raw"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn unavailable(program: &Path, error: io::Error) -> AudioError {
    AudioError::Unavailable(format!("{}: {error}", program.display()))
}

fn check_exit(status: ExitStatus) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(status.to_string()))
    }
}

async fn capture(
    program: &Path,
    tx: &mpsc::Sender<Result<Pcm, AudioError>>,
    tap: Option<&AudioTap>,
) -> Result<(), AudioError> {
    let mut child = command(program, "16000")
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| unavailable(program, err))?;
    // Dropping a capture stream must also interrupt a read from a silent device.
    let result = tokio::select! {
        _ = tx.closed() => Ok(()),
        result = read_frames(&mut child, tx, tap) => {
            result.map_err(|err| AudioError::Capture(err.to_string()))
        }
    };
    if child.id().is_some() {
        let _ = child.kill().await;
    }
    result
}

async fn read_frames(
    child: &mut Child,
    tx: &mpsc::Sender<Result<Pcm, AudioError>>,
    tap: Option<&AudioTap>,
) -> io::Result<()> {
    let mut stdout = child.stdout.take().unwrap();
    let mut frame = [0; CAPTURE_SAMPLES * 2];
    let mut filled = 0;
    let mut next_ns = 0;
    loop {
        let read = stdout.read(&mut frame[filled..]).await?;
        filled += read;
        if filled == frame.len() || read == 0 {
            if filled >= 2 {
                let samples: Pcm = frame[..filled]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|bytes| i16::from_le_bytes(*bytes))
                    .collect();
                if let Some(tap) = tap.filter(|tap| tap.is_active()) {
                    // arecord can deliver several packets in a single burst.
                    let duration =
                        samples.len() as u64 * 1_000_000_000 / u64::from(TAP_MIC_RATE_HZ);
                    let start = timestamp_ns().saturating_sub(duration).max(next_ns);
                    tap.try_push_mic(start, &samples);
                    next_ns = start + duration;
                }
                tx.send(Ok(samples))
                    .await
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
            }
            if read == 0 {
                if !filled.is_multiple_of(2) {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return check_exit(child.wait().await?);
            }
            filled = 0;
        }
    }
}

impl Session {
    fn start(program: &Path, first: Pcm, tap: Option<Arc<AudioTap>>) -> Result<Self, AudioError> {
        let mut child = command(program, "24000")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| unavailable(program, err))?;
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => child.kill().await,
                result = write_frames(&mut child, first, rx, tap.as_deref()) => {
                    if result.is_err() && child.id().is_some() {
                        let _ = child.kill().await;
                    }
                    result
                }
            }
        });
        let worker = task.abort_handle();
        let completion = async move {
            task.await
                .map_err(|err| err.to_string())?
                .map_err(|err| err.to_string())
        }
        .boxed()
        .shared();
        Ok(Self {
            tx,
            stop,
            worker,
            completion,
        })
    }
}

async fn write_frames(
    child: &mut Child,
    mut frame: Pcm,
    mut rx: mpsc::Receiver<Pcm>,
    tap: Option<&AudioTap>,
) -> io::Result<()> {
    // Allow two 20 ms packet intervals before signalling EOF to aplay.
    const IDLE: Duration = Duration::from_millis(40);
    // Keep the pipe in Child until a normal EOF. Cancelling this future must
    // signal the player before closing its pipe can trigger a device drain.
    let stdin = child.stdin.as_mut().unwrap();
    let mut buffer = [0; 4096];
    let mut next_ns = 0;
    loop {
        for samples in frame.chunks(buffer.len() / 2) {
            for (sample, bytes) in samples.iter().zip(buffer.as_chunks_mut::<2>().0.iter_mut()) {
                *bytes = sample.to_le_bytes();
            }
            stdin.write_all(&buffer[..samples.len() * 2]).await?;
            if let Some(tap) = tap.filter(|tap| tap.is_active()) {
                // Pipe acceptance gives a recording timestamp. aplay exposes
                // no device cursor that could confirm what the user heard.
                let start = timestamp_ns().max(next_ns);
                tap.try_push_playback(start, samples);
                next_ns =
                    start + samples.len() as u64 * 1_000_000_000 / u64::from(TAP_PLAYBACK_RATE_HZ);
            }
        }
        frame = match timeout(IDLE, rx.recv()).await {
            Ok(Some(next)) => next,
            Ok(None) => break,
            Err(_) => {
                // A sender may have committed a packet between timeout and close.
                rx.close();
                let Some(next) = rx.recv().await else { break };
                next
            }
        };
    }
    drop(child.stdin.take());
    check_exit(child.wait().await?)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use futures::StreamExt;

    use super::*;

    #[tokio::test]
    async fn failed_pipe_writes_do_not_reach_the_recorder() {
        let tap = AudioTap::new();
        let frames = tap.subscribe(1);
        let mut child = Command::new("true").stdin(Stdio::piped()).spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        child.wait().await.unwrap();
        // A sibling test between fork() and exec() can briefly keep the
        // O_CLOEXEC read end alive; wait until the kernel reports EPIPE before
        // calling write_frames().
        let mut broken = false;
        for _ in 0..50 {
            match pipe.write_all(&[0]).await {
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                    broken = true;
                    break;
                }
                Ok(()) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(err) => panic!("unexpected probe error: {err}"),
            }
        }
        assert!(broken, "pipe read end did not close after child exit");
        child.stdin = Some(pipe);
        let (_, rx) = mpsc::channel(1);
        let error = write_frames(&mut child, vec![123; 480], rx, Some(&tap))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(frames.try_recv().is_err());
    }

    #[tokio::test]
    async fn recording_observes_normalized_input_and_accepted_playback_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let program = |name: &str, script: &str| {
            let path = dir.path().join(name);
            fs::write(path.with_extension("sh"), script).unwrap();
            let fixture = Path::new(file!()).with_file_name("test_tool.sh");
            symlink(fixture.canonicalize().unwrap(), &path).unwrap();
            path
        };
        let tap = AudioTap::new();
        let frames = tap.subscribe(4);
        let mut audio = LinuxAudio::with_tap(Some(tap));
        assert_eq!(audio.playback_precision(), PlaybackPrecision::Unknown);
        audio.arecord = program(
            "record",
            r"head -c 640 /dev/zero; printf '\064\022\000\200'",
        );
        audio.aplay = program("play", "cat > accepted");

        let mut input = audio.capture_16k();
        assert_eq!(input.next().await.unwrap().unwrap(), [0; 320]);
        assert_eq!(input.next().await.unwrap().unwrap(), [0x1234, i16::MIN]);
        assert!(input.next().await.is_none());
        let mic = frames.try_recv().unwrap();
        let tail = frames.try_recv().unwrap();
        assert_eq!(mic.source, TapSource::Mic16k);
        assert_eq!(mic.samples, [0; 320]);
        assert_eq!(tail.samples, [0x1234, i16::MIN]);
        assert!(tail.timestamp_ns >= mic.timestamp_ns + 20_000_000);

        audio.play_24k(vec![123; 480]).await.unwrap();
        audio.play_24k(vec![-234; 480]).await.unwrap();
        assert_eq!(audio.playback_precision(), PlaybackPrecision::Unknown);
        assert!(audio.playback_position().is_none());
        timeout(Duration::from_secs(2), async {
            while audio.is_playing() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        audio.flush_playback().await.unwrap();
        assert!(audio.playback_position().is_none());
        let first = frames.try_recv().unwrap();
        let second = frames.try_recv().unwrap();
        assert_eq!(first.source, TapSource::Playback24k);
        assert_eq!(first.samples, [123; 480]);
        assert_eq!(second.samples, [-234; 480]);
        assert!(second.timestamp_ns >= first.timestamp_ns + 20_000_000);
        assert_eq!(
            fs::metadata(dir.path().join("accepted")).unwrap().len(),
            1_920
        );
    }
}
