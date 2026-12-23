//! Scriptable WebSocket inference endpoints bound exclusively to loopback.
//! A transparent Brain wrapper lets a test delay post-actuation observations
//! while continuing to pass audio, tool results and cancellation to the real
//! dialect implementation.
use super::WAIT;
use deskdive::{
    config::{AppConfig, CredentialsStore, ProviderConfig, SecretSource, SecretValue},
    control::{ActionPacing, ExecutionMode},
    models::{
        Brain, BrainEvent, BrainInput, Catalog, Ctx, Input, ModelBundle, ModelError, Output,
        RoutePlan,
    },
};
use futures::{
    SinkExt, StreamExt,
    channel::mpsc::{UnboundedSender, unbounded},
    future::{BoxFuture, ready},
    stream,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

pub type Socket = WebSocketStream<TcpStream>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Gemini,
    OpenAi,
    Qwen,
}

pub struct Peer {
    pub listener: TcpListener,
    pub app: AppConfig,
    pub dialect: Dialect,
}

struct LocalCredentials;
impl CredentialsStore for LocalCredentials {
    fn resolve(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(Option<SecretValue>, SecretSource), ModelError> {
        if provider.api_key_env.is_some() {
            Ok((
                Some(SecretValue::new("offline-fixture")),
                SecretSource::CredentialsFile,
            ))
        } else {
            Ok((None, SecretSource::Keyless))
        }
    }
    fn store(&self, _: &str, _: &SecretValue) -> Result<(), ModelError> {
        unreachable!("fixture never persists credentials")
    }
    fn remove(&self, _: &str) -> Result<(), ModelError> {
        unreachable!("fixture never persists credentials")
    }
}

impl Peer {
    pub async fn new(dialect: Dialect, tools: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (kind, protocol, model, credential) = match dialect {
            Dialect::Gemini => (
                "gemini",
                "gemini-live",
                "gemini-4-live",
                "api_key_env='DESKDIVE_LOOPBACK_FAKE_KEY'",
            ),
            Dialect::OpenAi => ("vllm-omni", "openai-realtime", "vision", ""),
            Dialect::Qwen => (
                "qwen",
                "dashscope-realtime",
                "qwen3.8-omni-flash-realtime",
                "api_key_env='DESKDIVE_LOOPBACK_FAKE_KEY'",
            ),
        };
        let mut app = AppConfig::from_toml_str(&format!(
            r#"
version=1
[routing]
brain="peer"
[providers.peer]
kind="{kind}"
protocol="{protocol}"
endpoint="ws://{}"
model="{model}"
tools={tools}
vision_max_edge=64
{credential}
"#,
            listener.local_addr().unwrap()
        ))
        .unwrap();
        app.control.execution_mode = ExecutionMode::Standard;
        app.control.pacing = ActionPacing::Fast;
        app.session_events.enabled = true;
        Self {
            listener,
            app,
            dialect,
        }
    }

    pub fn models(&self) -> ModelBundle {
        RoutePlan::resolve(&self.app, &Catalog::builtin())
            .unwrap()
            .bind(&self.app, &LocalCredentials, None)
            .unwrap()
    }

    pub async fn accept(&self) -> (Socket, Value) {
        let (tcp, _) = timeout(WAIT, self.listener.accept())
            .await
            .expect("offline inference connection")
            .unwrap();
        let mut ws = timeout(WAIT, accept_async(tcp)).await.unwrap().unwrap();
        let setup = if self.dialect == Dialect::Gemini {
            let setup = read(&mut ws).await;
            assert!(setup["setup"].is_object());
            send(&mut ws, json!({"setupComplete":{}})).await;
            setup["setup"].clone()
        } else {
            send(&mut ws, json!({"type":"session.created"})).await;
            let setup = read(&mut ws).await;
            assert_eq!(setup["type"], "session.update");
            send(
                &mut ws,
                json!({"type":"session.updated","session":setup["session"]}),
            )
            .await;
            setup["session"].clone()
        };
        (ws, setup)
    }

    pub async fn tool_click(&self, ws: &mut Socket, id: &str) {
        let args = json!({"target":{"point":{"x":0.3,"y":0.4}}});
        let packet = if self.dialect == Dialect::Gemini {
            json!({"toolCall":{"functionCalls":[{"id":id,"name":"click","args":args}]}})
        } else {
            json!({"type":"response.done","response":{"id":"response-1","status":"completed","output":[{"type":"function_call","call_id":id,"name":"click","arguments":args.to_string()}]}})
        };
        send(ws, packet).await;
    }
}

pub async fn send(ws: &mut Socket, value: Value) {
    timeout(WAIT, ws.send(Message::text(value.to_string())))
        .await
        .unwrap()
        .unwrap();
}

pub async fn read(ws: &mut Socket) -> Value {
    timeout(WAIT, async {
        loop {
            match ws.next().await.expect("inference peer closed").unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Ping(bytes) => ws.send(Message::Pong(bytes)).await.unwrap(),
                Message::Pong(_) => (),
                message => panic!("unexpected wire message: {message:?}"),
            }
        }
    })
    .await
    .expect("inference response deadline")
}

pub fn image(value: &Value) -> bool {
    value["realtimeInput"]["video"].is_object()
        || value["item"]["content"][0]["type"] == "input_image"
        || value["type"] == "input_image_buffer.append"
}

pub fn audio(value: &Value) -> bool {
    value["realtimeInput"]["audio"].is_object() || value["type"] == "input_audio_buffer.append"
}

pub fn continuation(value: &Value, dialect: Dialect) -> bool {
    if dialect == Dialect::Gemini {
        value.get("toolResponse").is_some()
    } else {
        value["type"] == "response.create"
    }
}

#[derive(Default)]
struct Trace {
    inputs: Mutex<Vec<BrainInput>>,
    events: Mutex<Vec<BrainEvent>>,
    block_frames: AtomicBool,
    deferred: Mutex<Option<BrainInput>>,
    injection: Mutex<Option<UnboundedSender<BrainInput>>>,
}

pub struct BrainTap {
    inner: Arc<dyn Brain>,
    trace: Arc<Trace>,
}
impl BrainTap {
    pub fn new(inner: Arc<dyn Brain>) -> Self {
        Self {
            inner,
            trace: Arc::default(),
        }
    }
    pub fn inputs(&self) -> Vec<BrainInput> {
        self.trace.inputs.lock().unwrap().clone()
    }
    pub fn events(&self) -> Vec<BrainEvent> {
        self.trace.events.lock().unwrap().clone()
    }
    pub fn freeze_frames(&self) {
        self.trace.block_frames.store(true, Ordering::SeqCst);
    }
    pub fn deferred(&self) -> Option<BrainInput> {
        self.trace.deferred.lock().unwrap().clone()
    }
    pub fn release_frames(&self) {
        self.trace.block_frames.store(false, Ordering::SeqCst);
        if let Some(frame) = self.trace.deferred.lock().unwrap().take() {
            self.inject(frame);
        }
    }
    pub fn inject(&self, input: BrainInput) {
        self.trace
            .injection
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .unbounded_send(input)
            .unwrap();
    }
}
impl Brain for BrainTap {
    fn supports_pointing(&self) -> bool {
        self.inner.supports_pointing()
    }
    fn usage(&self) -> deskdive::models::brain::Usage {
        self.inner.usage()
    }
    fn check_memory_reload(&self) -> Result<(), ModelError> {
        self.inner.check_memory_reload()
    }
    fn turn_timeout(&self) -> Option<Duration> {
        self.inner.turn_timeout()
    }
    fn retire_session<'a>(&'a self, session: &'a str) -> BoxFuture<'a, ()> {
        self.inner.retire_session(session)
    }
    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let (tx, rx) = unbounded();
        *self.trace.injection.lock().unwrap() = Some(tx);
        let trace = self.trace.clone();
        let tracked = input.filter_map(move |input| {
            trace.inputs.lock().unwrap().push(input.clone());
            if matches!(input, BrainInput::Observation { .. })
                && trace.block_frames.load(Ordering::SeqCst)
            {
                *trace.deferred.lock().unwrap() = Some(input);
                ready(None)
            } else {
                ready(Some(input))
            }
        });
        let trace = self.trace.clone();
        self.inner
            .open(ctx, stream::select(tracked, rx).boxed())
            .inspect(move |event| {
                if let Ok(event) = event {
                    trace.events.lock().unwrap().push(event.clone());
                }
            })
            .boxed()
    }
}

pub struct Standalone {
    pub input: UnboundedSender<BrainInput>,
    pub events: futures::channel::mpsc::UnboundedReceiver<Result<BrainEvent, ModelError>>,
    cancel: tokio_util::sync::CancellationToken,
}
impl Standalone {
    pub fn open(peer: &Peer) -> Self {
        let cancel = tokio_util::sync::CancellationToken::new();
        let ctx = Ctx {
            budget: None,
            memory: Default::default(),
            execution_mode: ExecutionMode::Standard,
            command_origin: None,
            session_id: "offline-continuity".into(),
            generation_id: 1,
            deadline: Instant::now() + Duration::from_secs(120),
            cancellation_token: cancel.clone(),
        };
        let (input, rx) = unbounded();
        let (tx, events) = unbounded();
        let mut out = peer.models().brain.open(ctx, rx.boxed());
        tokio::spawn(async move {
            while let Some(event) = out.next().await {
                if tx.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            input,
            events,
            cancel,
        }
    }
    pub fn offer(&self, input: BrainInput) {
        self.input.unbounded_send(input).unwrap();
    }
    pub async fn next(&mut self) -> BrainEvent {
        timeout(WAIT, self.events.next())
            .await
            .expect("inference event deadline")
            .expect("inference stream closed")
            .unwrap()
    }
}
impl Drop for Standalone {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
