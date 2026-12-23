//! Contained helpers and surface adapters. Long-lived ACP uplinks have a separate lifecycle.
use std::{
    ffi::OsString,
    io::{self, PipeReader, PipeWriter, Read, Write},
    path::PathBuf,
    process::Command,
    sync::{Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};

use futures::future::BoxFuture;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub const STATELESS_TIMEOUT: Duration = Duration::from_millis(250);
pub const ADAPTER_STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
pub const TEARDOWN_GRACE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperKind {
    SemanticEntry,
    SemanticSnapshot,
    PolicyEvaluator,
    ExternalSurface,
}

#[derive(Clone)]
pub struct HelperConfig {
    pub kind: HelperKind,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// From launch through the first reply. For adapters also bounds each
    /// subsequent call without limiting idle time between calls.
    pub timeout: Duration,
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
}

impl std::fmt::Debug for HelperConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperConfig")
            .field("kind", &self.kind)
            .field("args", &self.args.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperError {
    ContainmentUnavailable,
    SpawnFailed,
    Io,
    LimitExceeded,
    TimedOut,
    Cancelled,
    Exited,
}

/// The supervisor owns containment and reaping independently of callers.
pub trait Supervisor: Send + Sync {
    fn spawn(
        &self,
        config: HelperConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn Helper>, HelperError>>;
}

pub trait Helper: Send + Sync {
    fn send(&self, input: Vec<u8>) -> BoxFuture<'_, Result<(), HelperError>>;
    /// Return false without starting a record when its caller has withdrawn it.
    fn send_if(
        &self,
        input: Vec<u8>,
        eligible: Box<dyn FnOnce() -> bool + Send>,
    ) -> BoxFuture<'_, Result<bool, HelperError>> {
        Box::pin(async move {
            if !eligible() {
                return Ok(false);
            }
            self.send(input).await?;
            Ok(true)
        })
    }
    fn receive(&self) -> BoxFuture<'_, Result<Vec<u8>, HelperError>>;
    fn cancel(&self);
}

impl HelperConfig {
    pub fn new(
        kind: HelperKind,
        program: PathBuf,
        max_input_bytes: usize,
        max_output_bytes: usize,
    ) -> Self {
        Self {
            kind,
            program,
            args: Vec::new(),
            timeout: match kind {
                HelperKind::ExternalSurface => ADAPTER_STARTUP_TIMEOUT,
                _ => STATELESS_TIMEOUT,
            },
            max_input_bytes,
            max_output_bytes,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args).env_clear();
        #[cfg(target_os = "linux")]
        let names: &[&str] = match self.kind {
            HelperKind::SemanticSnapshot | HelperKind::SemanticEntry => &[
                "DBUS_SESSION_BUS_ADDRESS",
                "XDG_RUNTIME_DIR",
                "DISPLAY",
                "XAUTHORITY",
            ],
            HelperKind::ExternalSurface => &[
                "XDG_RUNTIME_DIR",
                "DISPLAY",
                "WAYLAND_DISPLAY",
                "XAUTHORITY",
            ],
            HelperKind::PolicyEvaluator => &[],
        };
        #[cfg(windows)]
        let names = ["SystemRoot"];
        #[cfg(not(any(target_os = "linux", windows)))]
        let names: &[&str] = &[];
        for name in names {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
    }
}

/// Stateless helpers exchange a single LF-delimited record. Surface adapters
/// exchange successive u32be-length-prefixed records. Limits exclude framing.
#[derive(Default)]
pub struct OsSupervisor;

// Only the final CLI shutdown waits for process-group/job teardown. Emergency
// input release and individual helper cancellation never join a thread.
static SUPERVISORS: std::sync::Mutex<Vec<(CancellationToken, thread::JoinHandle<()>)>> =
    std::sync::Mutex::new(Vec::new());

pub fn shutdown() {
    let deadline = Instant::now() + TEARDOWN_GRACE * 5;
    let mut pending = std::mem::take(&mut *SUPERVISORS.lock().unwrap());
    for (cancel, _) in &pending {
        cancel.cancel();
    }
    while !pending.is_empty() && Instant::now() < deadline {
        for (_, handle) in pending.extract_if(.., |(_, handle)| handle.is_finished()) {
            let _ = handle.join();
        }
        if !pending.is_empty() {
            thread::sleep(Duration::from_millis(3));
        }
    }
}

struct Session {
    cancel: CancellationToken,
    failure: OnceLock<HelperError>,
}

impl Session {
    fn stop(&self, error: HelperError) -> HelperError {
        let reason = *self.failure.get_or_init(|| error);
        self.cancel.cancel();
        reason
    }

    fn check(&self) -> Result<(), HelperError> {
        if self.cancel.is_cancelled() {
            Err(self
                .failure
                .get()
                .copied()
                .unwrap_or(HelperError::Cancelled))
        } else {
            Ok(())
        }
    }
}

struct OsHelper {
    session: Arc<Session>,
    input: Arc<Mutex<Option<PipeWriter>>>,
    replies: Mutex<mpsc::Receiver<Vec<u8>>>,
    adapter: bool,
    max_input: usize,
    timeout: Duration,
}

impl Supervisor for OsSupervisor {
    fn spawn(
        &self,
        config: HelperConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn Helper>, HelperError>> {
        Box::pin(async move {
            let session = Arc::new(Session {
                cancel: cancel.child_token(),
                failure: OnceLock::new(),
            });
            session.check()?;
            let guard = session.cancel.clone().drop_guard();
            let started = Instant::now();
            let timeout = config.timeout;
            if timeout.is_zero() {
                return Err(HelperError::TimedOut);
            }
            let (ready, launched) = oneshot::channel();
            {
                let token = session.cancel.clone();
                let mut supervisors = SUPERVISORS.lock().unwrap();
                supervisors.retain(|(_, thread)| !thread.is_finished());
                let thread = thread::Builder::new()
                    .name("deskdive-helper".into())
                    .spawn(move || supervise(&config, session, started, ready))
                    .map_err(|_| HelperError::SpawnFailed)?;
                supervisors.push((token, thread));
            }
            let helper = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(HelperError::Cancelled),
                result = tokio::time::timeout(timeout, launched) => result
                    .map_err(|_| HelperError::TimedOut)?
                    .map_err(|_| HelperError::SpawnFailed)??,
            };
            guard.disarm();
            Ok(Box::new(helper) as Box<dyn Helper>)
        })
    }
}

// Keep spawn, pipe monitoring, group/job termination and wait outside both the
// caller's runtime workers and its locks. Dropping a launch also cancels it.
fn supervise(
    config: &HelperConfig,
    session: Arc<Session>,
    started: Instant,
    ready: oneshot::Sender<Result<OsHelper, HelperError>>,
) {
    let launch = || {
        let (stdin, writer) = io::pipe().map_err(|_| HelperError::Io)?;
        let (reader, stdout) = io::pipe().map_err(|_| HelperError::Io)?;
        let command = config.command();
        session.check()?;
        let process = platform::spawn(command, stdin, stdout)?;
        Ok((process, writer, reader))
    };
    let (process, writer, reader) = match launch() {
        Ok(handles) => handles,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let (tx, rx) = mpsc::channel(1);
    let input = Arc::new(Mutex::new(Some(writer)));
    let helper = OsHelper {
        session: session.clone(),
        input: input.clone(),
        replies: Mutex::new(rx),
        adapter: config.kind == HelperKind::ExternalSurface,
        max_input: config.max_input_bytes,
        timeout: config.timeout,
    };
    if ready.send(Ok(helper)).is_err() {
        return;
    }
    if let Err(error) = pump(config, &session, started, &process, reader, &tx) {
        session.stop(error);
    }
    if let Ok(mut writer) = input.try_lock() {
        writer.take();
    }
}

fn pump(
    config: &HelperConfig,
    session: &Session,
    started: Instant,
    process: &platform::Process,
    mut stdout: PipeReader,
    replies: &mpsc::Sender<Vec<u8>>,
) -> Result<(), HelperError> {
    let adapter = config.kind == HelperKind::ExternalSurface;
    let mut startup = true;
    let mut complete = false;
    let mut record = Vec::new();
    let mut length = None;
    let mut buffer = [0; 8192];
    loop {
        session.check()?;
        if startup && started.elapsed() >= config.timeout {
            return Err(HelperError::TimedOut);
        }
        let status = process.exit_status().map_err(|_| HelperError::Io)?;
        if let Some(status) = status
            && (adapter || (config.kind == HelperKind::PolicyEvaluator && !status.success()))
        {
            return Err(HelperError::Exited);
        }
        // Recheck the pipe after draining buffered output. Never wait for
        // a descendant to close its inherited writer after the leader exits.
        let available = platform::available(&stdout, status.is_some()).map_err(|error| {
            if error.kind() == io::ErrorKind::BrokenPipe {
                HelperError::Exited
            } else {
                HelperError::Io
            }
        })?;
        if available == 0 || replies.capacity() == 0 {
            if status.is_some() {
                if complete {
                    return replies.try_send(record).map_err(|_| HelperError::Cancelled);
                }
                return Err(HelperError::Exited);
            }
            thread::sleep(Duration::from_millis(3));
            continue;
        }
        let mut count = available.min(buffer.len());
        if adapter {
            count = count.min(length.unwrap_or(4) - record.len());
        }
        let n = stdout
            .read(&mut buffer[..count])
            .map_err(|_| HelperError::Io)?;
        if n == 0 {
            return Err(HelperError::Exited);
        }
        if !adapter {
            if complete {
                return Err(HelperError::Io);
            }
            let end = buffer[..n].iter().position(|&b| b == b'\n');
            let part = &buffer[..end.unwrap_or(n)];
            if part.len() > config.max_output_bytes - record.len() {
                return Err(HelperError::LimitExceeded);
            }
            record.extend_from_slice(part);
            // A one-shot evaluator must finish within the original deadline.
            // Do not grant a pass on a prefix of a longer or delayed response.
            if config.kind == HelperKind::PolicyEvaluator {
                complete = end.is_some();
                if end.is_some_and(|i| i + 1 != n) {
                    return Err(HelperError::Io);
                }
            } else if end.is_some() {
                replies
                    .try_send(record)
                    .map_err(|_| HelperError::Cancelled)?;
                return Ok(());
            }
        } else {
            record.extend_from_slice(&buffer[..n]);
            if length.is_none() && record.len() == 4 {
                let size = u32::from_be_bytes(record[..].try_into().unwrap()) as usize;
                if size > config.max_output_bytes {
                    return Err(HelperError::LimitExceeded);
                }
                record.clear();
                length = Some(size);
            }
            if length == Some(record.len()) {
                replies
                    .try_send(std::mem::take(&mut record))
                    .map_err(|_| HelperError::Cancelled)?;
                startup = false;
                length = None;
            }
        }
    }
}

impl OsHelper {
    async fn run<T>(
        &self,
        operation: impl Future<Output = Result<T, HelperError>>,
    ) -> Result<T, HelperError> {
        self.session.check()?;
        // Interrupting a partial write must invalidate the entire transport.
        let guard = self.session.cancel.clone().drop_guard();
        let result = tokio::select! {
            biased;
            _ = self.session.cancel.cancelled() => Err(HelperError::Cancelled),
            result = tokio::time::timeout(self.timeout, operation) => result.unwrap_or(Err(HelperError::TimedOut)),
        };
        guard.disarm();
        self.session.check()?;
        result.map_err(|error| self.session.stop(error))
    }
}

fn prepare_input(input: &mut Vec<u8>, adapter: bool, limit: usize) -> Result<(), HelperError> {
    if !adapter && input.last() == Some(&b'\n') {
        input.pop();
    }
    if input.len() > limit || (adapter && input.len() > u32::MAX as usize) {
        return Err(HelperError::LimitExceeded);
    }
    if !adapter {
        if input.contains(&b'\n') {
            return Err(HelperError::Io);
        }
        input.push(b'\n');
    }
    Ok(())
}

impl Helper for OsHelper {
    fn send(&self, input: Vec<u8>) -> BoxFuture<'_, Result<(), HelperError>> {
        Box::pin(async move { self.send_if(input, Box::new(|| true)).await.map(drop) })
    }

    fn send_if(
        &self,
        mut input: Vec<u8>,
        eligible: Box<dyn FnOnce() -> bool + Send>,
    ) -> BoxFuture<'_, Result<bool, HelperError>> {
        Box::pin(self.run(async move {
            prepare_input(&mut input, self.adapter, self.max_input)?;
            let mut slot = self.input.lock().await;
            let mut pipe = slot.take().ok_or(HelperError::Exited)?;
            let adapter = self.adapter;
            let (writer, sent) = tokio::task::spawn_blocking(move || {
                // Both the writer lock and the blocking pool may have queued us.
                // After the first byte the whole record must be completed.
                if !eligible() {
                    return Ok((Some(pipe), false));
                }
                if adapter {
                    pipe.write_all(&(input.len() as u32).to_be_bytes())?;
                }
                pipe.write_all(&input)?;
                io::Result::Ok((adapter.then_some(pipe), true))
            })
            .await
            .map_err(|_| HelperError::Io)?
            .map_err(|_| HelperError::Io)?;
            *slot = writer;
            Ok(sent)
        }))
    }

    fn receive(&self) -> BoxFuture<'_, Result<Vec<u8>, HelperError>> {
        Box::pin(self.run(async {
            self.replies
                .lock()
                .await
                .recv()
                .await
                .ok_or(HelperError::Exited)
        }))
    }

    fn cancel(&self) {
        self.session.stop(HelperError::Cancelled);
    }
}

impl Drop for OsHelper {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests;
