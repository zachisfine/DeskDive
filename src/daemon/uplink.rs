use super::{SteerDelivery, acp, local_stream};
use crate::{
    config::{AppConfig, UplinkConfig, UplinkKind},
    control::CommandOutcome,
};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::VecDeque, io, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, mpsc, oneshot},
    time::timeout,
};

/// Local identity independent of provider session and JSON-RPC request IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobRef(pub uuid::Uuid);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptReceipt {
    pub job_ref: JobRef,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UplinkCapabilities {
    pub prompt: bool,
    pub steer: bool,
    pub cancel_job: bool,
    pub permissions: bool,
    pub progress: bool,
}

/// Only single-use options from the pending request reach the trusted surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentPermissionRequest {
    pub job_ref: JobRef,
    pub request_id: String,
    pub title: String,
    pub allow_once: Option<String>,
    pub reject_once: Option<String>,
}

/// Local decisions never cross daemon IPC or become desktop review approvals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentPermissionDecision {
    AllowOnce { option_id: String },
    RejectOnce { option_id: String },
    Cancelled,
}

impl AgentPermissionRequest {
    pub fn accepts(
        &self,
        job_ref: JobRef,
        request_id: &str,
        decision: &AgentPermissionDecision,
    ) -> bool {
        self.job_ref == job_ref && self.request_id == request_id && self.offers(decision)
    }

    pub(crate) fn offers(&self, decision: &AgentPermissionDecision) -> bool {
        let (offered, selected) = match decision {
            AgentPermissionDecision::AllowOnce { option_id } => (&self.allow_once, option_id),
            AgentPermissionDecision::RejectOnce { option_id } => (&self.reject_once, option_id),
            AgentPermissionDecision::Cancelled => return true,
        };
        !selected.trim().is_empty() && offered.as_ref() == Some(selected)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UplinkEvent {
    Progress {
        job_ref: JobRef,
        message: String,
    },
    Permission(AgentPermissionRequest),
    Finished {
        job_ref: JobRef,
        outcome: CommandOutcome,
    },
}

/// The adapter serializes prompts, queues steering and checks the current
/// (job, request, option) before forwarding a permission decision.
pub trait UplinkAdaptor: Send + Sync {
    fn capabilities(&self) -> UplinkCapabilities;
    fn prompt(&self, text: String) -> BoxFuture<'_, io::Result<PromptReceipt>>;
    fn next_event(&self) -> BoxFuture<'_, io::Result<Option<UplinkEvent>>>;
    fn steer(&self, job_ref: JobRef, text: String) -> BoxFuture<'_, io::Result<SteerDelivery>>;
    fn cancel_job(&self, job_ref: JobRef) -> BoxFuture<'_, io::Result<()>>;
    fn decide_permission(
        &self,
        job_ref: JobRef,
        request_id: String,
        decision: AgentPermissionDecision,
    ) -> BoxFuture<'_, io::Result<()>>;
}

/// Validate public, editable fields again at the point of use. No shell,
/// package installation or executable discovery is done by DeskDive.
pub fn from_config(config: &UplinkConfig) -> io::Result<Arc<dyn UplinkAdaptor>> {
    if !config.enabled {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut settings = AppConfig::default();
    settings.uplinks.insert("agent".into(), config.clone());
    let binary = config
        .executable
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = binary.strip_suffix(".exe").unwrap_or(&binary);
    if settings.validate().is_err()
        || binary.ends_with(".bat")
        || binary.ends_with(".cmd")
        || matches!(
            name,
            "sh" | "bash"
                | "dash"
                | "zsh"
                | "fish"
                | "cmd"
                | "powershell"
                | "pwsh"
                | "npx"
                | "npm"
                | "pnpm"
                | "yarn"
                | "bunx"
                | "uvx"
                | "curl"
                | "wget"
        )
        || config.argv.iter().any(|arg| {
            let flag = arg
                .split(['=', ':'])
                .next()
                .unwrap_or_default()
                .trim_start_matches('-')
                .replace('_', "-")
                .to_ascii_lowercase();
            [
                "api-key",
                "apikey",
                "token",
                "password",
                "secret",
                "authorization",
            ]
            .iter()
            .any(|key| flag == *key || flag.ends_with(&format!("-{key}")))
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid agent command",
        ));
    }
    let (events, receiver) = mpsc::channel(64);
    Ok(Arc::new(ProcessAdaptor {
        config: config.clone(),
        active: Mutex::new(None),
        events,
        receiver: Mutex::new(receiver),
    }))
}

type Reply<T> = oneshot::Sender<io::Result<T>>;

enum Control {
    Steer(String, Reply<SteerDelivery>),
    Cancel(Reply<()>),
    Decide(String, AgentPermissionDecision, Reply<()>),
}

struct ProcessAdaptor {
    config: UplinkConfig,
    active: Mutex<Option<(JobRef, mpsc::Sender<Control>)>>,
    events: mpsc::Sender<UplinkEvent>,
    receiver: Mutex<mpsc::Receiver<UplinkEvent>>,
}

impl ProcessAdaptor {
    async fn control<T>(
        &self,
        job: JobRef,
        command: impl FnOnce(Reply<T>) -> Control,
    ) -> io::Result<T> {
        let sender = self
            .active
            .lock()
            .await
            .as_ref()
            .filter(|(id, _)| *id == job)
            .map(|(_, tx)| tx.clone())
            .ok_or(io::ErrorKind::NotFound)?;
        let (tx, rx) = oneshot::channel();
        sender
            .send(command(tx))
            .await
            .map_err(|_| io::ErrorKind::NotFound)?;
        rx.await.map_err(|_| io::ErrorKind::NotFound)?
    }
}

impl UplinkAdaptor for ProcessAdaptor {
    fn capabilities(&self) -> UplinkCapabilities {
        UplinkCapabilities {
            prompt: true,
            steer: true,
            cancel_job: true,
            progress: true,
            permissions: self.config.kind == UplinkKind::Acp,
        }
    }

    fn prompt(&self, text: String) -> BoxFuture<'_, io::Result<PromptReceipt>> {
        Box::pin(async move {
            let mut active = self.active.lock().await;
            if active
                .as_ref()
                .is_some_and(|(_, sender)| !sender.is_closed())
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let mut child = Command::new(&self.config.executable)
                .args(&self.config.argv)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .inspect_err(|error| {
                    if self.config.kind == UplinkKind::Acp {
                        tracing::warn!(
                            stage = "spawn",
                            kind = ?error.kind(),
                            os_error = error.raw_os_error(),
                            "acp_launch_failed"
                        );
                    }
                })?;
            let job_ref = JobRef(uuid::Uuid::new_v4());
            let (tx, controls) = mpsc::channel(16);
            *active = Some((job_ref, tx));
            let events = self.events.clone();
            let kind = self.config.kind;
            tokio::spawn(async move {
                let outcome = run(&mut child, controls, &events, job_ref, kind, text).await;
                let _ = events
                    .send(UplinkEvent::Finished { job_ref, outcome })
                    .await;
            });
            Ok(PromptReceipt { job_ref })
        })
    }

    fn next_event(&self) -> BoxFuture<'_, io::Result<Option<UplinkEvent>>> {
        Box::pin(async move { Ok(self.receiver.lock().await.recv().await) })
    }

    fn steer(&self, job: JobRef, text: String) -> BoxFuture<'_, io::Result<SteerDelivery>> {
        Box::pin(self.control(job, |reply| Control::Steer(text, reply)))
    }

    fn cancel_job(&self, job: JobRef) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(self.control(job, Control::Cancel))
    }

    fn decide_permission(
        &self,
        job: JobRef,
        request: String,
        decision: AgentPermissionDecision,
    ) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(self.control(job, |reply| Control::Decide(request, decision, reply)))
    }
}

pub(super) enum Steering {
    Queued,
    Local,
    Codex { thread: String, turn: String },
}

pub(super) struct Session<'a> {
    pub job: JobRef,
    pub pending: Option<(AgentPermissionRequest, Value)>,
    pub cancel: Option<Value>,
    pub queue: VecDeque<String>,
    pub steering: Steering,
    pub events: &'a mpsc::Sender<UplinkEvent>,
    controls: mpsc::Receiver<Control>,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    cancelled: bool,
    next_id: u64,
}

pub(super) fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid agent response")
}

impl Session<'_> {
    pub async fn progress(&mut self, value: &Value) -> io::Result<()> {
        let Some(text) = value.as_str() else {
            return Ok(());
        };
        let message: String = text
            .chars()
            .filter(|ch| !ch.is_control())
            .take(256)
            .collect();
        if message.trim().is_empty() {
            return Ok(());
        }
        // Backpressure must not lose the newest chunk or strand a cancellation.
        // Keep space for a permission and a terminal event, even during a burst.
        let events = self.events;
        loop {
            tokio::select! {
                permits = events.reserve_many(3) => {
                    let mut permits = permits.map_err(|_| io::ErrorKind::BrokenPipe)?;
                    permits.next().unwrap().send(UplinkEvent::Progress { job_ref: self.job, message });
                    return Ok(());
                }
                command = self.controls.recv() => self.handle(command).await?,
            }
        }
    }

    pub async fn send(&mut self, frame: Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        timeout(Duration::from_secs(5), self.input.write_all(&bytes)).await??;
        Ok(())
    }

    pub async fn steer(&mut self, text: String) -> io::Result<SteerDelivery> {
        match &self.steering {
            Steering::Queued => {
                self.queue.push_back(text);
                return Ok(SteerDelivery::Queued);
            }
            Steering::Local => {
                self.send(json!({"type":"steer","job_ref":self.job,"text":text}))
                    .await?
            }
            Steering::Codex { thread, turn } => {
                self.next_id += 1;
                self.send(json!({"id":self.next_id,"method":"turn/steer","params":{"threadId":thread,"expectedTurnId":turn,"input":[{"type":"text","text":text}]}})).await?;
            }
        }
        Ok(SteerDelivery::Forwarded)
    }

    async fn handle(&mut self, command: Option<Control>) -> io::Result<()> {
        match command.ok_or(io::ErrorKind::BrokenPipe)? {
            Control::Steer(text, reply) => {
                if reply.is_closed() {
                    return Ok(());
                }
                if self.queue.len() >= 16 {
                    let _ = reply.send(Err(io::ErrorKind::WouldBlock.into()));
                } else {
                    match self.steer(text).await {
                        Ok(delivery) => {
                            let _ = reply.send(Ok(delivery));
                        }
                        Err(error) => {
                            // A timed-out write may be partial. Never reuse this stream.
                            let _ = reply.send(Err(error.kind().into()));
                            return Err(error);
                        }
                    }
                }
            }
            Control::Cancel(reply) => {
                self.cancelled = true;
                let _ = reply.send(Ok(()));
                if let Some(frame) = self.cancel.take() {
                    self.send(frame).await?;
                }
                if let Some((_, id)) = self.pending.take() {
                    self.send(acp::response(id, AgentPermissionDecision::Cancelled))
                        .await?;
                }
                return Err(io::ErrorKind::Interrupted.into());
            }
            Control::Decide(request, decision, reply) => {
                if !self
                    .pending
                    .as_ref()
                    .is_some_and(|(offer, _)| offer.accepts(self.job, &request, &decision))
                {
                    let _ = reply.send(Err(io::ErrorKind::InvalidInput.into()));
                    return Ok(());
                }
                let (_, id) = self.pending.take().unwrap();
                self.send(acp::response(id, decision)).await?;
                let _ = reply.send(Ok(()));
            }
        }
        Ok(())
    }

    pub async fn read(&mut self) -> io::Result<Value> {
        const MAX: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        const READ_TIMEOUT: Duration = Duration::from_secs(120);
        let deadline = tokio::time::sleep(READ_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            // read_until is cancellation-safe, including a partial frame interrupted by steering.
            let mut limited = (&mut self.output).take(MAX - bytes.len() as u64);
            let command = tokio::select! {
                _ = &mut deadline => return Err(io::Error::new(io::ErrorKind::TimedOut, "uplink read timed out")),
                n = limited.read_until(b'\n', &mut bytes) => {
                    if n? == 0 || bytes.last() != Some(&b'\n') {
                        return Err(invalid());
                    }
                    return Ok(serde_json::from_slice(&bytes)?);
                }
                command = self.controls.recv() => command,
            };
            self.handle(command).await?;
        }
    }
}

async fn run(
    child: &mut Child,
    controls: mpsc::Receiver<Control>,
    events: &mpsc::Sender<UplinkEvent>,
    job: JobRef,
    kind: UplinkKind,
    text: String,
) -> CommandOutcome {
    let mut session = Session {
        job,
        pending: None,
        cancel: None,
        queue: VecDeque::new(),
        steering: Steering::Queued,
        events,
        controls,
        input: child.stdin.take().unwrap(),
        output: BufReader::new(child.stdout.take().unwrap()),
        cancelled: false,
        next_id: 4,
    };
    let result = match kind {
        UplinkKind::Acp => acp::AcpClient::run(&mut session, text).await,
        UplinkKind::LocalStream => local_stream::run(&mut session, text).await,
        UplinkKind::CodexAppServer => local_stream::run_codex(&mut session, text).await,
    };
    let outcome = if session.cancelled {
        drop(session.input);
        let _ = timeout(Duration::from_millis(500), child.wait()).await;
        CommandOutcome::Cancelled
    } else {
        result.unwrap_or(CommandOutcome::Failed)
    };
    let _ = child.kill().await;
    outcome
}
