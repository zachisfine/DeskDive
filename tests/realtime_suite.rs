//! Public role bindings exercised against real loopback WebSocket and HTTP peers.
#[path = "models_motor_fixtures.rs"]
pub mod fixture;
#[path = "control_support.rs"]
pub mod support;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    config::{AppConfig, EnvFileStore},
    control::{
        ExecutionEpoch, ExecutionMode, PointingCue, ProposalOrigin, RefusalCode, ResultMsg, StepRef,
    },
    desktop::{NormPoint, Observation, ObservationRef, Rect},
    frame::FrameDelivery,
    models::{
        Brain, BrainEvent, BrainInput, Catalog, ConnectionId, Ctx, ExchangeRef, FrameRecipient,
        FrameView, ModelBundle, ModelError, MotorGoal, PendingVisualContinuation, ResponseBinding,
        RoutePlan, SessionMeter, SpeechEvent, Target, brain::history::EpochId, routing,
    },
    surface::frame::FrameSequence,
};
use futures::{
    SinkExt, StreamExt, TryStreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
    stream,
};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};

type Socket = WebSocketStream<TcpStream>;
const WAIT: Duration = Duration::from_secs(4);

fn context(mode: ExecutionMode) -> Ctx {
    Ctx {
        budget: None,
        memory: Default::default(),
        execution_mode: mode,
        command_origin: None,
        session_id: "realtime".into(),
        generation_id: 42,
        deadline: Instant::now() + Duration::from_secs(15),
        cancellation_token: Default::default(),
    }
}

fn models(
    listener: &TcpListener,
    kind: &str,
    protocol: &str,
    path: &str,
    extra: &str,
    routing: &str,
    meter: &SessionMeter,
) -> ModelBundle {
    let app = AppConfig::from_toml_str(&format!(
        r#"
        version=1
        [routing]
        {routing}
        [providers.peer]
        kind="{kind}"
        protocol="{protocol}"
        endpoint="ws://{}{path}"
        {extra}
    "#,
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let plan = RoutePlan::resolve(&app, &Catalog::builtin()).unwrap();
    let home = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(home.path().join("env"));
    plan.bind(&app, &store, Some(meter.clone())).unwrap()
}

struct Client {
    brain: Arc<dyn Brain>,
    input: UnboundedSender<BrainInput>,
    polls: Arc<AtomicUsize>,
    events: UnboundedReceiver<Result<BrainEvent, ModelError>>,
}

impl Client {
    fn open(models: ModelBundle, ctx: Ctx) -> Self {
        assert!(models.capabilities.brain_audio_input);
        assert!(models.capabilities.brain_video);
        let (input, mut source) = unbounded();
        let polls = Arc::new(AtomicUsize::new(0));
        let counter = polls.clone();
        let source = stream::poll_fn(move |cx| {
            counter.fetch_add(1, Ordering::Relaxed);
            source.poll_next_unpin(cx)
        });
        let (tx, events) = unbounded();
        let mut stream = models.brain.open(ctx, source.boxed());
        tokio::spawn(async move {
            while let Some(event) = stream.next().await {
                if tx.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            brain: models.brain,
            input,
            polls,
            events,
        }
    }
    async fn next(&mut self) -> BrainEvent {
        timeout(WAIT, self.events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn standard(listener: &TcpListener) -> (Self, Socket) {
        let models = models(
            listener,
            "vllm-omni",
            "openai-realtime",
            "/v1",
            "model='vision'\nvision_max_edge=16\ntimeout_secs=1",
            r#"brain="peer""#,
            &SessionMeter::new(None),
        );
        let mut client = Self::open(models, context(ExecutionMode::Standard));
        let mut socket = accept(listener, "/v1/realtime?model=vision", None).await;
        configure(&mut socket).await;
        assert!(matches!(
            client.next().await,
            BrainEvent::EpochStarted { .. }
        ));
        (client, socket)
    }
}

async fn read(socket: &mut Socket) -> Value {
    let frame = timeout(WAIT, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_slice(&frame.into_data()).unwrap()
}

async fn send(socket: &mut Socket, value: Value) {
    socket.send(Message::text(value.to_string())).await.unwrap()
}

async fn accept(listener: &TcpListener, path: &str, header: Option<&str>) -> Socket {
    let (tcp, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    upgrade(tcp, path, header).await
}

async fn upgrade(tcp: TcpStream, path: &str, header: Option<&str>) -> Socket {
    accept_hdr_async(tcp, |req: &Request, res: Response| {
        assert_eq!(req.uri().to_string(), path);
        assert!(!req.headers().contains_key("proxy-authorization"));
        assert!(!req.headers().contains_key("x-project"));
        let auth = req.headers().get("authorization");
        let google = req.headers().get("x-goog-api-key");
        match header {
            Some("google") => {
                assert_eq!(google.unwrap(), "deskdive");
                assert!(auth.is_none());
            }
            Some("bearer") => {
                assert_eq!(auth.unwrap(), "Bearer deskdive");
                assert!(google.is_none());
            }
            _ => assert!(auth.is_none() && google.is_none()),
        }
        Ok(res)
    })
    .await
    .unwrap()
}

async fn run_model_routes(endpoint: &str) {
    let url = url::Url::parse(endpoint).unwrap();
    assert!(routing::endpoint_reachable(&url).await);
    deskdive::diagnostics::probe(&url).await.unwrap();
    let mut app = AppConfig::from_toml_str(&format!(
        r#"
        version=1
        [routing]
        brain="live"
        motor="pointer"
        [providers.live]
        kind="openai"
        protocol="openai-realtime"
        endpoint="{endpoint}"
        model="vision"
        api_key_env="CARGO_PKG_NAME"
        http_headers={{x-project="http-only"}}
        [providers.pointer]
        kind="dexter"
        endpoint="{endpoint}"
        api_key_env="CARGO_PKG_NAME"
        http_headers={{x-project="http-only"}}
    "#
    ))
    .unwrap();
    let store = EnvFileStore::new("unused");
    assert!(routing::authenticate_realtime(&app.providers["live"], &store).await);
    let models = routing::build_models_for_app(&app, &store).unwrap();
    let ctx = context(ExecutionMode::Standard);
    let mut brain = models.brain.open(ctx.clone(), stream::pending().boxed());
    assert!(matches!(
        brain.try_next().await.unwrap(),
        Some(BrainEvent::EpochStarted { .. })
    ));
    drop(brain);

    app.routing.brain = "disabled".into();
    app.routing.speech = "live".into();
    let models = routing::build_models_for_app(&app, &store).unwrap();
    let speech = models
        .speech
        .open(ctx.clone(), stream::iter([vec![5, 10]]).boxed());
    let events = speech.try_collect::<Vec<_>>().await.unwrap();
    assert!(events.contains(&SpeechEvent::Final("ok".into())));

    let goal = MotorGoal::Locate {
        query: Target::Query("Edit".into()),
    };
    let mut motor = models
        .motor
        .run(ctx, goal, stream::iter([observation()]).boxed());
    // The peer closes after reading the initial v106 config.
    assert!(matches!(
        motor.next().await,
        Some(Err(ModelError::Transport(_)))
    ));
}

#[tokio::test]
async fn probes_stay_direct_while_auth_brain_speech_and_dexter_use_connect() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ORIGIN: &str = "DESKDIVE_TEST_WS_ORIGIN";
    if let Ok(endpoint) = std::env::var(ORIGIN) {
        return run_model_routes(&endpoint).await;
    }
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = origin.local_addr().unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .kill_on_drop(true)
        .arg("--exact")
        .arg("probes_stay_direct_while_auth_brain_speech_and_dexter_use_connect")
        .env(ORIGIN, format!("ws://{addr}"))
        .env(
            "HTTP_PROXY",
            format!("http://{}", proxy.local_addr().unwrap()),
        )
        .env("ALL_PROXY", "unsupported://unused")
        .env("NO_PROXY", "other.invalid")
        .env_remove("REQUEST_METHOD");
    let client = async {
        let result = child.output().await.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    };
    let tunnel = async |path: &str| {
        let (mut tcp, _) = tokio::select! {
            _ = origin.accept() => panic!("{path} bypassed the proxy"),
            result = proxy.accept() => result.unwrap(),
        };
        let expected = format!("CONNECT {addr} HTTP/1.1\r\nHost: {addr}\r\n\r\n");
        let mut head = vec![0; expected.len()];
        tcp.read_exact(&mut head).await.unwrap();
        assert_eq!(head, expected.as_bytes());
        tcp.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        upgrade(tcp, path, Some("bearer")).await
    };
    let server = async {
        let (mut probe, _) = origin.accept().await.unwrap();
        assert_eq!(probe.read(&mut [0]).await.unwrap(), 0);
        accept(&origin, "/", None).await;
        for _ in 0..2 {
            configure(&mut tunnel("/v1/realtime?model=vision").await).await;
        }
        let mut speech = tunnel("/v1/realtime?intent=transcription").await;
        configure(&mut speech).await;
        assert_eq!(read(&mut speech).await["type"], "input_audio_buffer.append");
        assert_eq!(read(&mut speech).await["type"], "input_audio_buffer.commit");
        send(&mut speech, json!({"type":"conversation.item.input_audio_transcription.completed","transcript":"ok"})).await;
        let mut motor = tunnel("/ws").await;
        let packet = motor.next().await.unwrap().unwrap().into_data();
        let config: Value = rmp_serde::from_slice(&packet).unwrap();
        assert_eq!(config["type"], "config");
        assert_eq!(config["protocol_version"], 106);
    };
    timeout(WAIT, async { tokio::join!(client, server) })
        .await
        .unwrap();
}

async fn configure(socket: &mut Socket) -> Value {
    send(socket, json!({"type":"session.created"})).await;
    let mut update = read(socket).await;
    assert_eq!(update["type"], "session.update");
    send(
        socket,
        json!({"type":"session.updated","session":update["session"]}),
    )
    .await;
    update["session"].take()
}

#[tokio::test]
async fn standard_realtime_uses_one_wire_for_local_and_authenticated_presets() {
    for (kind, base) in [
        ("vllm-omni", "/edge"),
        ("sglang-omni", "/edge/v1/"),
        ("llama.cpp", "/edge/v1/realtime"),
        ("openai", "/edge/v1/realtime/"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth = kind == "openai";
        let key = if auth {
            r#"api_key_env="CARGO_PKG_NAME""#
        } else {
            ""
        };
        let extra = format!("model='family/vision'\n{key}");
        let models = models(
            &listener,
            kind,
            "openai-realtime",
            base,
            &extra,
            r#"brain="peer""#,
            &SessionMeter::new(None),
        );
        let mut client = Client::open(models, context(ExecutionMode::Guide));
        client
            .input
            .unbounded_send(BrainInput::Text("status".into()))
            .unwrap();
        let mut ws = accept(
            &listener,
            "/edge/v1/realtime?model=family%2Fvision",
            auth.then_some("bearer"),
        )
        .await;
        send(&mut ws, json!({"type":"session.created"})).await;
        let update = read(&mut ws).await;
        let session = &update["session"];
        assert_eq!(session["type"], "realtime");
        assert_eq!(
            session["audio"]["input"]["format"],
            json!({"type":"audio/pcm","rate":24000})
        );
        assert_eq!(
            session["audio"]["input"]["turn_detection"]["create_response"],
            false
        );
        assert_eq!(session["output_modalities"], json!(["audio"]));
        assert!(session.get("turn_detection").is_none());
        let tools = session["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "observe"));
        assert!(
            !tools
                .iter()
                .any(|t| t["name"] == "click" || t["name"] == "action_block")
        );
        assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());
        send(&mut ws, json!({"type":"session.updated","session":session})).await;
        assert!(matches!(
            client.next().await,
            BrainEvent::EpochStarted { .. }
        ));
        assert_eq!(
            read(&mut ws).await["item"]["content"][0],
            json!({"type":"input_text","text":"status"})
        );
        assert_eq!(read(&mut ws).await["type"], "response.create");
        send(
            &mut ws,
            json!({"type":"response.created","response":{"id":"turn"}}),
        )
        .await;
        send(
            &mut ws,
            json!({"type":"response.output_text.delta","response_id":"turn","delta":"ok"}),
        )
        .await;
        send(
            &mut ws,
            json!({"type":"response.done","response":{"id":"turn","status":"completed"}}),
        )
        .await;
        assert_eq!(client.next().await, BrainEvent::TextDelta("ok".into()));
        assert_eq!(client.next().await, BrainEvent::Finished);
    }
}

#[tokio::test]
async fn three_protocols_share_warm_turns_pricing_and_the_next_dispatch_limit() {
    for (kind, protocol, model, path, unit_cost) in [
        (
            "openai",
            "openai-realtime",
            "gpt-4o",
            "/v1/realtime?model=gpt-4o",
            35,
        ),
        (
            "qwen",
            "dashscope-realtime",
            "qwen3.8-omni-flash-realtime",
            "/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime",
            3,
        ),
        (
            "gemini",
            "gemini-live",
            "gemini-4-live",
            "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
            12,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let meter = SessionMeter::new(Some(2 * unit_cost));
        let gemini = protocol == "gemini-live";
        let extra = format!(
            r#"
            model="{model}"
            api_key_env="CARGO_PKG_NAME"
            cache={{id_slot=3,prompt_cache_key="fixed"}}
            [control]
            action_block_enabled=true
        "#
        );
        let models = models(
            &listener,
            kind,
            protocol,
            "",
            &extra,
            r#"brain="peer""#,
            &meter,
        );
        let mut client = Client::open(models, context(ExecutionMode::Standard));
        let mut ws = accept(
            &listener,
            path,
            Some(if gemini { "google" } else { "bearer" }),
        )
        .await;
        let tools = if gemini {
            let setup = read(&mut ws).await;
            assert_eq!(setup["setup"]["model"], "models/gemini-4-live");
            send(&mut ws, json!({"setupComplete":{}})).await;
            setup["setup"]["tools"][0]["functionDeclarations"].clone()
        } else {
            let session = configure(&mut ws).await;
            if kind == "qwen" {
                assert_eq!(session["turn_detection"]["type"], "semantic_vad");
                assert_eq!(session["cache_prompt"], true);
                assert_eq!(session["id_slot"], 3);
                assert_eq!(session["prompt_cache_key"], "fixed");
            }
            session["tools"].clone()
        };
        assert!(
            tools
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "action_block")
        );
        assert!(matches!(
            client.next().await,
            BrainEvent::EpochStarted { .. }
        ));
        for (index, id) in [(1, "first"), (2, "next")] {
            client
                .input
                .unbounded_send(BrainInput::Text(id.into()))
                .unwrap();
            let input = read(&mut ws).await;
            if gemini {
                assert_eq!(input["realtimeInput"]["text"], id);
                send(&mut ws,json!({"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":10,"responseTokenCount":1}})).await;
            } else {
                assert_eq!(input["item"]["content"][0]["text"], id);
                assert_eq!(read(&mut ws).await["type"], "response.create");
                send(&mut ws,json!({"type":"response.done","response":{"id":id,"status":"completed","usage":{"input_tokens":10,"output_tokens":1}}})).await;
            }
            assert_eq!(client.next().await, BrainEvent::Finished);
            assert_eq!(meter.known_micro_usd(), index * unit_cost);
        }
        assert_eq!(client.brain.usage().input_tokens, 20);
        client
            .input
            .unbounded_send(BrainInput::Text("blocked".into()))
            .unwrap();
        assert!(matches!(
            timeout(WAIT, client.events.next()).await.unwrap(),
            Some(Err(ModelError::Unavailable(_)))
        ));
        assert!(!matches!(ws.next().await,Some(Ok(frame)) if frame.is_text()));
    }
}

async fn gemini_with_early_turn_complete() -> (Client, Socket) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let models = models(
        &listener,
        "gemini",
        "gemini-live",
        "",
        "model='gemini-4-live'\napi_key_env='CARGO_PKG_NAME'",
        r#"brain="peer""#,
        &SessionMeter::new(None),
    );
    let mut client = Client::open(models, context(ExecutionMode::Standard));
    let mut ws = accept(
        &listener,
        "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
        Some("google"),
    )
    .await;
    assert_eq!(
        read(&mut ws).await["setup"]["model"],
        "models/gemini-4-live"
    );
    send(&mut ws, json!({"setupComplete":{}})).await;
    assert!(matches!(
        client.next().await,
        BrainEvent::EpochStarted { .. }
    ));
    client
        .input
        .unbounded_send(BrainInput::Text("go".into()))
        .unwrap();
    assert_eq!(read(&mut ws).await["realtimeInput"]["text"], "go");
    send(
        &mut ws,
        json!({"toolCall":{"functionCalls":[{"id":"first","name":"inspect","args":{}}]}}),
    )
    .await;
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    assert!(matches!(
        client.next().await,
        BrainEvent::Update { envelope, .. } if envelope.command_id == "first"
    ));

    // A pong confirms the client processed turnComplete before we answer or drop input.
    ws.send(Message::Ping(Default::default())).await.unwrap();
    assert!(matches!(
        timeout(WAIT, ws.next()).await.unwrap(),
        Some(Ok(Message::Pong(_)))
    ));
    let early = futures::poll!(client.events.next());
    assert!(
        early.is_pending(),
        "unexpected event before tool result: {early:?}"
    );
    (client, ws)
}

#[tokio::test]
async fn gemini_early_turn_complete_keeps_audio_and_the_next_tool_in_the_same_turn() {
    async fn answer(client: &Client, ws: &mut Socket, id: &str) {
        client
            .input
            .unbounded_send(BrainInput::ToolResult {
                command_id: id.into(),
                result: ResultMsg::Planned {
                    observation_id: 8,
                    preview: None,
                },
            })
            .unwrap();
        assert_eq!(
            read(ws).await["toolResponse"]["functionResponses"][0]["id"],
            id
        );
    }

    let (mut client, mut ws) = gemini_with_early_turn_complete().await;
    answer(&client, &mut ws, "first").await;
    send(
        &mut ws,
        json!({"serverContent":{"modelTurn":{"parts":[
            {"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AQD//w=="}}
        ]}}}),
    )
    .await;
    send(
        &mut ws,
        json!({"toolCall":{"functionCalls":[{"id":"second","name":"inspect","args":{}}]}}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Audio(vec![1, -1]));
    assert!(matches!(
        client.next().await,
        BrainEvent::Update { envelope, .. } if envelope.command_id == "second"
    ));
    answer(&client, &mut ws, "second").await;
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    assert_eq!(client.next().await, BrainEvent::Finished);
    client.input.close_channel();
    assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
}

#[tokio::test]
async fn gemini_early_turn_complete_finishes_on_eof_with_an_unanswered_tool() {
    let (mut client, mut ws) = gemini_with_early_turn_complete().await;
    drop(client.input);
    assert!(matches!(
        timeout(WAIT, client.events.next()).await.unwrap(),
        Some(Ok(BrainEvent::Finished))
    ));
    assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
    assert!(matches!(
        timeout(WAIT, ws.next()).await.unwrap(),
        Some(Ok(Message::Close(_)))
    ));
}

fn observation() -> Observation {
    Observation {
        observation_id: 19,
        captured_at: Instant::now(),
        bounds: Rect {
            x: 0,
            y: 0,
            width: 32,
            height: 24,
        },
        frame: Arc::new(image::RgbaImage::new(32, 24)),
        monitors: vec![],
        active_window: None,
        pointer: None,
    }
}

#[test]
fn post_action_continuation_requires_the_current_clean_inference_receipt() {
    let now = Instant::now();
    let exchange = ExchangeRef {
        connection_id: ConnectionId(11),
        prompt_epoch: EpochId(2),
        stream_turn: 3,
        exchange_id: 7,
    };
    let origin = ProposalOrigin {
        session_id: "visual-barrier".into(),
        epoch: ExecutionEpoch(4),
        generation_id: 12,
        turn_id: 5,
    };
    let binding = ResponseBinding {
        exchange,
        origin: origin.clone(),
    };
    let step = StepRef {
        origin,
        proposal_id: 8,
        step_index: 0,
    };
    let source = |id: u64| ObservationRef {
        surface_id: 1,
        observation_id: id.try_into().unwrap(),
    };
    let frame = |sequence| FrameSequence {
        stream_generation: exchange.connection_id.0,
        sequence,
    };
    let pending = PendingVisualContinuation::new(
        step.clone(),
        exchange,
        source(20),
        6,
        now,
        now + Duration::from_secs(10),
    );
    let baseline = deskdive::models::FrameDelivery {
        recipient: FrameRecipient::Inference(exchange),
        frame: frame(1),
        source: source(19),
        view: FrameView::Clean,
        acknowledged_baseline: None,
    };
    let post_action = deskdive::models::FrameDelivery {
        frame: frame(2),
        source: source(20),
        ..baseline
    };
    let ready = |delivery, base| pending.ready(now, &binding, 6, frame(2), delivery, base);
    assert_eq!(ready(None, Some(baseline)), Ok(false));
    assert_eq!(ready(Some(baseline), Some(baseline)), Ok(false));
    assert_eq!(ready(Some(post_action), None), Ok(true));
    for unrelated in [
        deskdive::models::FrameDelivery {
            recipient: FrameRecipient::FrameTap(deskdive::host::ClientId(uuid::Uuid::nil())),
            ..post_action
        },
        deskdive::models::FrameDelivery {
            view: FrameView::Decorated,
            ..post_action
        },
        deskdive::models::FrameDelivery {
            recipient: FrameRecipient::Inference(ExchangeRef {
                stream_turn: 2,
                ..exchange
            }),
            ..post_action
        },
        deskdive::models::FrameDelivery {
            source: source(19),
            ..post_action
        },
        deskdive::models::FrameDelivery {
            frame: frame(3),
            ..post_action
        },
    ] {
        assert_eq!(
            ready(Some(unrelated), Some(baseline)),
            Ok(false),
            "{unrelated:?}"
        );
    }

    let unchanged = deskdive::models::FrameDelivery {
        acknowledged_baseline: Some(baseline.frame),
        ..post_action
    };
    assert_eq!(ready(Some(unchanged), None), Ok(false));
    assert_eq!(ready(Some(unchanged), Some(baseline)), Ok(true));
    for invalid in [
        deskdive::models::FrameDelivery {
            view: FrameView::Decorated,
            ..baseline
        },
        deskdive::models::FrameDelivery {
            source: ObservationRef {
                surface_id: 2,
                ..baseline.source
            },
            ..baseline
        },
        deskdive::models::FrameDelivery {
            acknowledged_baseline: Some(frame(0)),
            ..baseline
        },
        deskdive::models::FrameDelivery {
            recipient: FrameRecipient::FrameTap(deskdive::host::ClientId(uuid::Uuid::nil())),
            ..baseline
        },
    ] {
        assert_eq!(ready(Some(unchanged), Some(invalid)), Ok(false));
    }
    assert_eq!(pending.deadline, now + Duration::from_secs(1));
    assert_eq!(
        pending.ready(
            pending.deadline - Duration::from_millis(1),
            &binding,
            6,
            frame(2),
            None,
            Some(baseline)
        ),
        Ok(false)
    );
    assert_eq!(
        pending.ready(
            pending.deadline,
            &binding,
            6,
            frame(2),
            Some(post_action),
            None
        ),
        Err(RefusalCode::FrameDeliveryTimeout)
    );
    let shorter = PendingVisualContinuation::new(
        step,
        exchange,
        source(20),
        6,
        now,
        now + Duration::from_millis(250),
    );
    assert_eq!(shorter.deadline, now + Duration::from_millis(250));
    assert_eq!(
        pending.ready(now, &binding, 7, frame(2), Some(post_action), None),
        Err(RefusalCode::FrameDeliveryUnavailable)
    );

    // Reusing the socket cannot make an acknowledgement from the old Turn eligible.
    let successor = ResponseBinding {
        exchange: ExchangeRef {
            stream_turn: 4,
            ..exchange
        },
        origin: ProposalOrigin {
            generation_id: 13,
            turn_id: 6,
            ..binding.origin.clone()
        },
    };
    for wrong in [
        ResponseBinding {
            exchange,
            origin: successor.origin.clone(),
        },
        ResponseBinding {
            exchange: successor.exchange,
            origin: binding.origin.clone(),
        },
        successor.clone(),
    ] {
        assert_eq!(
            pending.ready(now, &wrong, 6, frame(2), Some(post_action), None),
            Err(RefusalCode::FrameDeliveryUnavailable)
        );
    }
    let mut active = Some(binding.clone());
    let mut waiting = Some(pending);
    assert!(!successor.retire(&mut active, &mut waiting));
    assert!(active.is_some() && waiting.is_some());
    assert!(binding.retire(&mut active, &mut waiting));
    assert!(active.is_none() && waiting.is_none());
}

#[tokio::test]
async fn pointing_sends_two_real_items_and_never_aliases_a_mark_as_clean() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut client, mut ws) = Client::standard(&listener).await;
    let mut source = observation();
    let original = source.frame.as_raw().clone();
    let input = client.input.clone();
    let offer = |source: &Observation| {
        input
            .unbounded_send(BrainInput::Observation {
                observation: source.clone(),
                scene_revision: 4,
            })
            .unwrap();
    };
    offer(&source);
    let clean = read(&mut ws).await;
    assert_eq!(clean["item"]["content"][0]["type"], "input_image");
    let BrainEvent::FrameDelivery {
        epoch,
        delivery: FrameDelivery::Sent(19),
    } = client.next().await
    else {
        panic!("expected a clean baseline")
    };
    let next_interval = || async {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
    };
    next_interval().await;
    source.observation_id = 20;
    offer(&source);
    assert_eq!(
        client.next().await,
        BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Unchanged {
                observation_id: 20,
                last_sent_observation_id: 19
            },
        }
    );
    let point = |epoch, scene_revision, position| {
        input
            .unbounded_send(BrainInput::Pointing {
                epoch,
                observation: source.clone(),
                scene_revision,
                cue: PointingCue {
                    observation_id: 20,
                    point: position,
                },
            })
            .unwrap();
    };
    let held = Some(NormPoint { x: 0.5, y: 0.5 });
    let mut stale = epoch;
    stale.connection_id.0 += 1;
    point(stale, 4, held);
    point(epoch, 3, held);
    point(epoch, 4, held);
    point(epoch, 4, None);
    let marked = read(&mut ws).await;
    assert_eq!(marked["item"]["content"][0]["type"], "input_image");
    assert_ne!(marked, clean);
    assert_eq!(read(&mut ws).await, clean);
    let sent = |id| BrainEvent::FrameDelivery {
        epoch,
        delivery: FrameDelivery::Sent(id),
    };
    // Standalone Brain streams expose legacy ACKs only for clean evidence.
    // The marked upload must not emit a Sent receipt before the clear.
    assert_eq!(client.next().await, sent(20));
    assert!(client.events.try_recv().is_err());

    // Advance past the normal image interval but stay below the heartbeat.
    tokio::task::yield_now().await;
    let polls = client.polls.load(Ordering::Relaxed);
    next_interval().await;
    tokio::task::yield_now().await;
    assert_eq!(client.polls.load(Ordering::Relaxed), polls);

    point(epoch, 4, held);
    assert_eq!(read(&mut ws).await, marked);
    assert!(
        timeout(Duration::from_millis(50), client.events.next())
            .await
            .is_err()
    );
    next_interval().await;
    let mut newer = source.clone();
    newer.observation_id = 21;
    offer(&newer);
    assert_eq!(client.next().await, sent(21));
    assert_eq!(read(&mut ws).await, clean);
    point(epoch, 4, held);
    point(epoch, 4, None);
    assert!(
        timeout(Duration::from_millis(100), ws.next())
            .await
            .is_err()
    );
    assert_eq!(client.brain.usage().images_sent, 5);
    assert_eq!(client.brain.usage().frames_skipped, 1);
    assert_eq!(source.frame.as_raw(), &original);
}

#[test]
fn cancellation_discards_a_blocked_pointing_encode_and_queued_release() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, mut ws) = Client::standard(&listener).await;
        let source = observation();
        client
            .input
            .unbounded_send(BrainInput::Observation {
                observation: source.clone(),
                scene_revision: 4,
            })
            .unwrap();
        let clean = read(&mut ws).await;
        assert_eq!(clean["item"]["content"][0]["type"], "input_image");
        let BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(19),
        } = client.next().await
        else {
            panic!("expected the initial upload")
        };

        let input = client.input.clone();
        let cue = |point| {
            input
                .unbounded_send(BrainInput::Pointing {
                    epoch,
                    observation: source.clone(),
                    scene_revision: 4,
                    cue: PointingCue {
                        observation_id: 19,
                        point,
                    },
                })
                .unwrap()
        };
        cue(Some(NormPoint { x: 0.5, y: 0.5 }));
        assert_ne!(read(&mut ws).await, clean);
        assert!(
            timeout(Duration::from_millis(50), client.events.next())
                .await
                .is_err()
        );
        // Keep the next movement blocked until the server cancels.
        let (release, gate) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || gate.recv_timeout(WAIT));
        let point = Some(NormPoint { x: 0.2, y: 0.8 });
        cue(point);
        cue(None);
        input
            .unbounded_send(BrainInput::Audio(vec![1; 32]))
            .unwrap();
        assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
        send(
            &mut ws,
            json!({"type":"response.done","response":{"id":"old","status":"cancelled"}}),
        )
        .await;
        assert_eq!(client.next().await, BrainEvent::Interrupted);
        release.send(()).unwrap();
        worker.await.unwrap().unwrap();
        // A retained socket needs its clean replacement, but no receipt or
        // marked motion from the retired response belongs to the new turn.
        assert_eq!(read(&mut ws).await, clean);
        cue(point);
        input
            .unbounded_send(BrainInput::Audio(vec![2; 32]))
            .unwrap();
        assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
        assert!(
            timeout(Duration::from_millis(100), ws.next())
                .await
                .is_err()
        );
        assert!(client.events.try_recv().is_err());
        assert_eq!(client.brain.usage().images_sent, 3);
    });
}

#[tokio::test]
async fn image_is_a_conversation_item_without_pcm_and_microphone_keeps_its_rate_across_packets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut client, mut ws) = Client::standard(&listener).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    client
        .input
        .unbounded_send(BrainInput::Text("inspect".into()))
        .unwrap();
    client
        .input
        .unbounded_send(BrainInput::Observation {
            scene_revision: 4,
            observation: observation(),
        })
        .unwrap();
    assert_eq!(read(&mut ws).await["item"]["content"][0]["text"], "inspect");
    let image = read(&mut ws).await;
    assert_eq!(image["type"], "conversation.item.create");
    let content = &image["item"]["content"][0];
    assert_eq!(content["type"], "input_image");
    let data = content["image_url"]
        .as_str()
        .unwrap()
        .strip_prefix("data:image/jpeg;base64,")
        .unwrap();
    let image = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
    assert_eq!((image.width(), image.height()), (16, 12));
    assert!(
        content["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/jpeg;base64,/9j/")
    );
    assert!(matches!(
        client.next().await,
        BrainEvent::FrameDelivery {
            delivery: FrameDelivery::Sent(19),
            ..
        }
    ));
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(
        &mut ws,
        json!({"type":"response.done","response":{"id":"text","status":"completed"}}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Finished);
    let mut bytes = Vec::new();
    for samples in [vec![1], vec![5, 10, 14]] {
        client
            .input
            .unbounded_send(BrainInput::Audio(samples))
            .unwrap();
        let audio = read(&mut ws).await;
        assert_eq!(audio["type"], "input_audio_buffer.append");
        bytes.extend(STANDARD.decode(audio["audio"].as_str().unwrap()).unwrap());
    }
    let expected: Vec<_> = [1i16, 3, 5, 10, 12, 14]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();
    assert_eq!(bytes, expected);
    client.input.close_channel();
    assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.commit");
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(
        &mut ws,
        json!({"type":"response.output_audio.delta","delta":"AQD//w=="}),
    )
    .await;
    send(
        &mut ws,
        json!({"type":"response.output_audio_transcript.delta","delta":"ready"}),
    )
    .await;
    send(&mut ws,json!({"type":"response.done","response":{"id":"spoken","status":"completed","usage":{"input_tokens":9,"input_tokens_details":{"audio_tokens":4,"image_tokens":5}}}})).await;
    assert_eq!(client.next().await, BrainEvent::Audio(vec![1, -1]));
    assert_eq!(client.next().await, BrainEvent::TextDelta("ready".into()));
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
    let usage = client.brain.usage();
    assert_eq!(
        (
            usage.images_sent,
            usage.audio_input_tokens,
            usage.image_input_tokens
        ),
        (1, 4, 5)
    );
}

#[tokio::test]
async fn local_interruption_is_delivered_before_the_upstream_cancel_write() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bundle = models(
        &listener,
        "vllm-omni",
        "openai-realtime",
        "/v1",
        "model='vision'",
        r#"brain="peer""#,
        &SessionMeter::new(None),
    );
    let (_input, rx) = unbounded();
    // Poll the real adapter directly. Between output polls its producer is
    // suspended, so no server-side socket-buffer timing assumption is needed.
    let mut events = bundle
        .brain
        .open(context(ExecutionMode::Standard), rx.boxed());
    let (mut ws, event) = tokio::join!(
        async {
            let mut ws = accept(&listener, "/v1/realtime?model=vision", None).await;
            configure(&mut ws).await;
            ws
        },
        events.next()
    );
    assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
    send(
        &mut ws,
        json!({"type":"response.created","response":{"id":"old"}}),
    )
    .await;
    send(
        &mut ws,
        json!({"type":"response.output_text.delta","response_id":"old","delta":"working"}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        BrainEvent::TextDelta("working".into())
    );
    send(&mut ws, json!({"type":"input_audio_buffer.speech_started"})).await;
    assert_eq!(
        timeout(WAIT, events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        BrainEvent::Interrupted
    );
    assert!(
        timeout(Duration::from_millis(100), ws.next())
            .await
            .is_err(),
        "upstream cancel was written before local notification"
    );

    let peer = async {
        assert_eq!(
            read(&mut ws).await,
            json!({"type":"response.cancel","response_id":"old"})
        );
        send(
            &mut ws,
            json!({"type":"response.done","response":{"id":"old","status":"cancelled"}}),
        )
        .await;
        send(
            &mut ws,
            json!({"type":"response.created","response":{"id":"new"}}),
        )
        .await;
        send(
            &mut ws,
            json!({"type":"response.output_text.delta","response_id":"new","delta":"redirected"}),
        )
        .await;
    };
    let (event, ()) = tokio::join!(timeout(WAIT, events.next()), peer);
    assert_eq!(
        event.unwrap().unwrap().unwrap(),
        BrainEvent::TextDelta("redirected".into())
    );
}

#[tokio::test]
async fn fresh_stop_after_barge_in_terminates_before_a_replacement_frame() {
    stop_after_barge_in(false).await;
}

#[tokio::test]
async fn fresh_stop_after_barge_in_survives_a_bare_inspect_without_vision() {
    stop_after_barge_in(true).await;
}

async fn stop_after_barge_in(inspect: bool) {
    use deskdive::control::{SessionState, start_control};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bundle = models(
        &listener,
        "vllm-omni",
        "openai-realtime",
        "/v1",
        "model='vision'",
        r#"brain="peer""#,
        &SessionMeter::new(None),
    );
    let io = Arc::new(support::Harness::default());
    let owner = start_control(support::config(), io.clone(), io.clone(), None, bundle)
        .await
        .unwrap();
    owner.command("describe the screen".into()).await.unwrap();
    let mut ws = accept(&listener, "/v1/realtime?model=vision", None).await;
    if inspect {
        send(&mut ws, json!({"type":"session.created"})).await;
        assert_eq!(read(&mut ws).await["type"], "session.update");
        send(
            &mut ws,
            json!({"type":"session.updated","session":{"capabilities":{"vision":false}}}),
        )
        .await;
    } else {
        configure(&mut ws).await;
    }
    while read(&mut ws).await["type"] != "response.create" {}
    let opening = owner.status().await.unwrap();
    for event in [
        json!({"type":"response.created","response":{"id":"old"}}),
        json!({"type":"response.output_text.delta","response_id":"old","delta":"working"}),
        json!({"type":"input_audio_buffer.speech_started"}),
    ] {
        send(&mut ws, event).await;
    }
    while read(&mut ws).await["type"] != "response.cancel" {}
    let current = owner.status().await.unwrap();
    assert!(current.generation_id > opening.generation_id);
    assert_eq!(current.observation_id, None);
    send(
        &mut ws,
        json!({"type":"response.done","response":{"id":"old","status":"cancelled"}}),
    )
    .await;
    let call = |id: &str, name: &str| {
        [
            json!({"type":"response.created","response":{"id":id}}),
            json!({"type":"response.done","response":{"id":id,"status":"completed","output":[
                {"type":"function_call","name":name,"call_id":name,"arguments":"{}"}
            ]}}),
        ]
    };
    if inspect {
        // A fresh tool that cannot rebind still needs a refusal to retire its ID.
        send(
            &mut ws,
            json!({"type":"response.created","response":{"id":"early"}}),
        )
        .await;
        send(&mut ws, json!({"type":"response.done","response":{"id":"early","status":"completed","output":[
            {"type":"function_call","name":"text","call_id":"early","arguments":r#"{"text":"too soon"}"#}
        ]}})).await;
        let refused = read(&mut ws).await;
        assert_eq!(refused["item"]["call_id"], "early");
        assert!(refused["item"]["output"].as_str().unwrap().contains("nack"));
        assert_eq!(read(&mut ws).await["type"], "response.create");
        for event in call("look", "inspect") {
            send(&mut ws, event).await;
        }
        assert_eq!(read(&mut ws).await["item"]["call_id"], "inspect");
        assert_eq!(read(&mut ws).await["type"], "response.create");
        assert!(owner.status().await.unwrap().observation_id.is_some());
    }
    for event in call("new", "stop") {
        send(&mut ws, event).await;
    }
    timeout(WAIT, async {
        while owner.status().await.unwrap().state != SessionState::Terminated {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fresh Stop was discarded");
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn interrupted_response_is_cancelled_once_and_late_payloads_cannot_run_tools() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut client, mut ws) = Client::standard(&listener).await;
    for packet in [
        json!({"type":"response.created","response":{"id":"old"}}),
        json!({"type":"response.function_call_arguments.done","response_id":"old","name":"inspect","call_id":"stale","arguments":"{}"}),
        json!({"type":"input_audio_buffer.speech_started"}),
        json!({"type":"input_audio_buffer.speech_started"}),
    ] {
        send(&mut ws, packet).await;
    }
    assert_eq!(
        read(&mut ws).await,
        json!({"type":"response.cancel","response_id":"old"})
    );
    assert_eq!(client.next().await, BrainEvent::Interrupted);
    client
        .input
        .unbounded_send(BrainInput::Audio(vec![1; 320]))
        .unwrap();
    assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
    send(&mut ws, json!({"type":"input_audio_buffer.speech_stopped"})).await;
    assert_eq!(read(&mut ws).await["type"], "response.create");
    let cancelled = json!({"type":"response.done","response":{"id":"old","status":"cancelled","usage":{"input_tokens":4}}});
    for packet in [
        json!({"type":"response.created","response":{"id":"old"}}),
        json!({"type":"response.created","response":{"id":"fresh"}}),
        json!({"type":"response.created","response":{"id":"old"}}),
        json!({"type":"response.output_audio.delta","response_id":"old","delta":"not valid base64"}),
        json!({"type":"response.function_call_arguments.done","response_id":"old","name":"inspect","call_id":"stale","arguments":"{"}),
        cancelled.clone(),
        cancelled,
        json!({"type":"response.output_text.delta","response_id":"fresh","delta":"ok"}),
        json!({"type":"response.done","response":{"id":"fresh","status":"completed","usage":{"input_tokens":7}}}),
    ] {
        send(&mut ws, packet).await;
    }
    assert_eq!(client.next().await, BrainEvent::TextDelta("ok".into()));
    assert_eq!(client.next().await, BrainEvent::Finished);
    assert_eq!(client.brain.usage().input_tokens, 11);
}

#[tokio::test]
async fn standard_tool_batch_waits_for_success_returns_every_result_and_retries_together() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut client, mut ws) = Client::standard(&listener).await;
    let first = json!({"type":"function_call","name":"inspect","call_id":"a","arguments":"{}"});
    let bad = json!({"type":"function_call","name":"action_block","call_id":"b","arguments":r#"{"steps":[{"wait":{"ms":1}}]}"#});
    send(&mut ws,json!({"type":"response.done","response":{"id":"bad","status":"completed","output":[first,bad]}})).await;
    for (id, status) in [("a", "skipped"), ("b", "failed")] {
        let message = read(&mut ws).await;
        assert_eq!(message["item"]["call_id"], id);
        let feedback: Value =
            serde_json::from_str(message["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(feedback["status"], status);
    }
    assert_eq!(read(&mut ws).await["type"], "response.create");
    assert_eq!(client.brain.usage().retries, 1);
    let corrected =
        json!({"type":"function_call","name":"wait","call_id":"b","arguments":r#"{"ms":1}"#});
    send(
        &mut ws,
        json!({"type":"response.created","response":{"id":"fixed"}}),
    )
    .await;
    send(&mut ws,json!({"type":"response.function_call_arguments.done","response_id":"fixed","name":"inspect","call_id":"a","arguments":"{}"})).await;
    send(&mut ws,json!({"type":"response.done","response":{"id":"fixed","status":"completed","output":[{"type":"function_call","call_id":"a"},corrected]}})).await;
    for (seq, id) in [(1, "a"), (2, "b")] {
        let BrainEvent::Update { envelope, .. } = client.next().await else {
            panic!("expected tool")
        };
        assert_eq!(envelope.seq, seq);
        assert_eq!(envelope.command_id, id);
        client
            .input
            .unbounded_send(BrainInput::ToolResult {
                command_id: id.into(),
                result: ResultMsg::Planned {
                    observation_id: 8,
                    preview: None,
                },
            })
            .unwrap();
        let answer = read(&mut ws).await;
        assert_eq!(answer["item"]["type"], "function_call_output");
        assert_eq!(answer["item"]["call_id"], id);
    }
    assert_eq!(read(&mut ws).await["type"], "response.create");
    send(
        &mut ws,
        json!({"type":"response.done","response":{"id":"final","status":"completed"}}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Finished);
}

#[tokio::test]
async fn standard_click_continuation_waits_for_new_or_unchanged_post_action_frame() {
    use deskdive::{
        control::{Action, Evidence, Update},
        models::Verdict,
    };

    for changed in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, mut ws) = Client::standard(&listener).await;
        let before = observation();
        let offer = |observation| BrainInput::Observation {
            observation,
            scene_revision: 4,
        };
        client.input.unbounded_send(offer(before.clone())).unwrap();
        let image = read(&mut ws).await;
        let BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(19),
        } = client.next().await
        else {
            panic!("expected a delivered baseline");
        };
        send(&mut ws, json!({"type":"response.done","response":{"id":"click-request","status":"completed","output":[
            {"type":"function_call","call_id":"click-once","name":"click","arguments":r#"{"target":{"point":{"x":0.3,"y":0.4}},"count":1}"#}
        ]}})).await;
        let BrainEvent::Update {
            envelope,
            update: Update::Ready(Action::Click { count: 1, .. }),
        } = client.next().await
        else {
            panic!("expected one click");
        };
        assert_eq!(envelope.observation_id, Some(19));
        client
            .input
            .unbounded_send(BrainInput::ToolResult {
                command_id: envelope.command_id,
                result: ResultMsg::Verified(Evidence {
                    observation_id: 20,
                    verdict: Verdict::Confirmed {
                        reason: "applied".into(),
                    },
                    elapsed: Duration::ZERO,
                }),
            })
            .unwrap();
        assert_eq!(read(&mut ws).await["item"]["call_id"], "click-once");

        // An older capture and real microphone traffic can arrive while the
        // repaint is pending. Neither releases response.create.
        client.input.unbounded_send(offer(before.clone())).unwrap();
        client
            .input
            .unbounded_send(BrainInput::Audio(vec![2; 32]))
            .unwrap();
        assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
        assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
        assert!(client.events.try_recv().is_err());
        let mut after = before;
        after.observation_id = 20;
        after.captured_at = Instant::now();
        if changed {
            after.frame = Arc::new(image::RgbaImage::from_pixel(32, 24, image::Rgba([255; 4])));
        }
        client.input.unbounded_send(offer(after)).unwrap();
        let delivery = if changed {
            let next = read(&mut ws).await;
            assert_eq!(next["item"]["content"][0]["type"], "input_image");
            assert_ne!(next, image);
            FrameDelivery::Sent(20)
        } else {
            FrameDelivery::Unchanged {
                observation_id: 20,
                last_sent_observation_id: 19,
            }
        };
        assert_eq!(
            client.next().await,
            BrainEvent::FrameDelivery { epoch, delivery }
        );
        assert_eq!(read(&mut ws).await["type"], "response.create");
        send(
            &mut ws,
            json!({"type":"response.done","response":{"id":"after-click","status":"completed"}}),
        )
        .await;
        assert_eq!(client.next().await, BrainEvent::Finished);
        assert_eq!(
            client.brain.usage().images_sent,
            if changed { 2 } else { 1 }
        );
        assert_eq!(client.brain.usage().retries, 0);
    }
}

#[tokio::test]
async fn realtime_peer_close_is_clean_only_after_turn_completion() {
    for completed in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, mut ws) = Client::standard(&listener).await;
        client
            .input
            .unbounded_send(BrainInput::Text("hello".into()))
            .unwrap();
        assert_eq!(read(&mut ws).await["type"], "conversation.item.create");
        assert_eq!(read(&mut ws).await["type"], "response.create");
        if completed {
            send(
                &mut ws,
                json!({"type":"response.done","response":{"id":"one","status":"completed"}}),
            )
            .await;
            assert_eq!(client.next().await, BrainEvent::Finished);
        }
        ws.close(None).await.unwrap();
        if !completed {
            assert!(matches!(timeout(WAIT, client.events.next()).await.unwrap(),
                Some(Err(ModelError::Transport(message))) if message == "WebSocket closed before turn completed"));
        }
        assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn aggregate_interrupted_http_array_does_not_retry_a_rejected_call() {
    let ctx = context(ExecutionMode::Guide);
    let rejected = json!({
        "type":"update",
        "envelope":{"session_id":ctx.session_id,"generation_id":ctx.generation_id,
            "seq":1,"command_id":"retired","scene_revision":0},
        "update":{"ready":{"text":"obsolete"}}
    });
    let (endpoint, server) = fixture::http(vec![json!([{"type":"interrupted"}, rejected])]).await;
    let profile = fixture::profile("aggregate", Some(endpoint));
    let brain = deskdive::models::aggregate::build(&profile, Some("fixture"))
        .unwrap()
        .brain;
    let input = stream::iter([BrainInput::Text("go".into())]).boxed();
    let events = brain.open(ctx, input).try_collect::<Vec<_>>().await;
    server.await.unwrap();
    assert_eq!(brain.usage().retries, 0);
    assert_eq!(events.unwrap(), [BrainEvent::Interrupted]);
}

#[tokio::test]
async fn aggregate_installs_and_retires_a_snapshot_only_after_matching_ack_and_grant() {
    use deskdive::{
        config::EpochSnapshot,
        models::{
            LifecycleCapabilities, ProfileConfig, aggregate,
            brain::{EpochRotation, history::EpochRotationReason},
        },
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bundle = aggregate::build_with_lifecycle(
        &ProfileConfig {
            adapter: "aggregate".into(),
            endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
            ..Default::default()
        },
        Some("fixture"),
        LifecycleCapabilities {
            install_snapshot: true,
            drain: true,
            frame_delivery: true,
            pointing: true,
        },
    )
    .unwrap();
    assert!(bundle.brain.check_memory_reload().is_ok());
    assert!(bundle.brain.supports_pointing());
    let mut client = Client::open(bundle, context(ExecutionMode::Standard));
    client
        .input
        .unbounded_send(BrainInput::Text("initial".into()))
        .unwrap();
    let mut ws =
        tokio_tungstenite::accept_async(timeout(WAIT, listener.accept()).await.unwrap().unwrap().0)
            .await
            .unwrap();
    let install = read(&mut ws).await;
    let initial = &install["input"];
    assert_eq!(initial["type"], "install_snapshot");
    assert_eq!(initial["epoch"]["prompt_epoch"], "1");
    assert_eq!(initial["context_revision"], "0");
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    assert!(client.events.try_recv().is_err());
    let installed = |snapshot: &Value| json!({"type":"installed","epoch":snapshot["epoch"],"context_revision":snapshot["context_revision"]});
    send(&mut ws, installed(initial)).await;
    let BrainEvent::EpochStarted {
        connection_id,
        prompt_epoch,
    } = client.next().await
    else {
        panic!("expected an acknowledged initial epoch");
    };
    assert_eq!(read(&mut ws).await["input"]["text"], "initial");
    let rotation = EpochRotation {
        connection_id,
        prompt_epoch,
        reason: EpochRotationReason::ModeChanged,
    };
    client
        .input
        .unbounded_send(BrainInput::FlushEpoch {
            rotation,
            replacement: Arc::new(EpochSnapshot {
                execution_mode: ExecutionMode::Guide,
                anchors: Default::default(),
                summary: "retained commit".into(),
                memory: None,
            }),
        })
        .unwrap();
    let drain = read(&mut ws).await;
    assert_eq!(
        drain["input"],
        json!({"type":"drain","epoch":initial["epoch"]})
    );
    assert!(
        timeout(Duration::from_millis(80), client.events.next())
            .await
            .is_err()
    );
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    send(&mut ws, json!({"type":"finished"})).await;
    assert_eq!(client.next().await, BrainEvent::Finished);
    send(&mut ws, json!({"type":"drained","epoch":initial["epoch"]})).await;
    assert_eq!(client.next().await, BrainEvent::BarrierReady(rotation));
    let mut stale = rotation;
    stale.prompt_epoch.0 += 1;
    client
        .input
        .unbounded_send(BrainInput::RotateEpoch(stale))
        .unwrap();
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    client
        .input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let replacement = read(&mut ws).await;
    let snapshot = &replacement["input"];
    assert_eq!(snapshot["type"], "install_snapshot");
    assert_eq!(
        snapshot["epoch"]["connection_id"],
        initial["epoch"]["connection_id"]
    );
    assert_eq!(snapshot["epoch"]["prompt_epoch"], "2");
    assert_eq!(snapshot["execution_mode"], "guide");
    assert_eq!(
        snapshot["reference_prefix"],
        r#"Session history: "retained commit""#
    );
    assert!(
        replacement["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["name"] != "click")
    );
    assert!(
        timeout(Duration::from_millis(80), client.events.next())
            .await
            .is_err()
    );
    assert_eq!(client.brain.usage().rotations, 0);
    send(&mut ws, installed(snapshot)).await;
    assert_eq!(
        client.next().await,
        BrainEvent::EpochStarted {
            connection_id,
            prompt_epoch: EpochId(prompt_epoch.0 + 1)
        }
    );
    assert_eq!(client.brain.usage().rotations, 1);
    client
        .input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    client
        .input
        .unbounded_send(BrainInput::Text("next".into()))
        .unwrap();
    assert_eq!(read(&mut ws).await["input"]["text"], "next");
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    assert_eq!(client.brain.usage().rotations, 1);
    client.input.close_channel();
    assert_eq!(read(&mut ws).await["input"]["type"], "end");
    send(&mut ws, json!({"type":"end"})).await;
    assert!(timeout(WAIT, client.events.next()).await.unwrap().is_none());
}

#[tokio::test]
async fn aggregate_legacy_gateway_returns_typed_unsupported_without_lifecycle_upload() {
    use deskdive::{
        config::EpochSnapshot,
        models::{
            LifecycleOperation, ProfileConfig, aggregate,
            brain::{EpochRotation, history::EpochRotationReason},
        },
    };
    let rotation = EpochRotation {
        connection_id: ConnectionId(1),
        prompt_epoch: EpochId(1),
        reason: EpochRotationReason::MemoryReloaded,
    };
    for (input, operation) in [
        (
            BrainInput::FlushEpoch {
                rotation,
                replacement: Arc::new(EpochSnapshot {
                    execution_mode: ExecutionMode::Standard,
                    anchors: Default::default(),
                    summary: String::new(),
                    memory: None,
                }),
            },
            LifecycleOperation::InstallSnapshot,
        ),
        (BrainInput::RotateEpoch(rotation), LifecycleOperation::Drain),
        (
            BrainInput::Pointing {
                epoch: rotation.epoch(),
                observation: observation(),
                scene_revision: 4,
                cue: PointingCue {
                    observation_id: 19,
                    point: Some(NormPoint { x: 0.5, y: 0.5 }),
                },
            },
            LifecycleOperation::Pointing,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bundle = aggregate::build(
            &ProfileConfig {
                adapter: "aggregate".into(),
                endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
                ..Default::default()
            },
            Some("fixture"),
        )
        .unwrap();
        assert!(!bundle.brain.supports_pointing());
        assert!(matches!(
            bundle.brain.check_memory_reload(),
            Err(ModelError::Unsupported(LifecycleOperation::InstallSnapshot))
        ));
        let mut client = Client::open(bundle, context(ExecutionMode::Standard));
        let mut ws = tokio_tungstenite::accept_async(
            timeout(WAIT, listener.accept()).await.unwrap().unwrap().0,
        )
        .await
        .unwrap();
        client
            .input
            .unbounded_send(BrainInput::Text("legacy command".into()))
            .unwrap();
        assert_eq!(read(&mut ws).await["input"]["text"], "legacy command");
        client.input.unbounded_send(input).unwrap();
        assert!(
            matches!(timeout(WAIT, client.events.next()).await.unwrap(), Some(Err(ModelError::Unsupported(actual))) if actual == operation)
        );
        assert!(
            !matches!(timeout(WAIT, ws.next()).await.unwrap(), Some(Ok(message)) if message.is_text())
        );
    }
}

#[tokio::test]
async fn standalone_realtime_speech_commits_once_without_creating_a_model_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let models = models(
        &listener,
        "openai",
        "openai-realtime",
        "/v1",
        r#"model="transcribe""#,
        r#"speech="peer""#,
        &SessionMeter::new(None),
    );
    let input = stream::iter([vec![5, 10]]).boxed();
    let events = models.speech.open(context(ExecutionMode::Standard), input);
    let server = async {
        let mut ws = accept(&listener, "/v1/realtime?intent=transcription", None).await;
        let session = configure(&mut ws).await;
        assert_eq!(session["type"], "transcription");
        assert_eq!(
            session["audio"]["input"]["turn_detection"],
            json!({"type":"server_vad"})
        );
        assert_eq!(
            session["audio"]["input"]["transcription"]["model"],
            "transcribe"
        );
        assert!(session.get("tools").is_none());
        assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.append");
        assert_eq!(read(&mut ws).await["type"], "input_audio_buffer.commit");
        send(
            &mut ws,
            json!({"type":"conversation.item.input_audio_transcription.delta","delta":"go"}),
        )
        .await;
        send(&mut ws,json!({"type":"conversation.item.input_audio_transcription.completed","transcript":"go now"})).await;
        assert!(
            timeout(WAIT, ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_close()
        );
    };
    let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
    assert_eq!(
        events.unwrap(),
        [
            SpeechEvent::SpeechStarted,
            SpeechEvent::Partial("go".into()),
            SpeechEvent::Final("go now".into()),
            SpeechEvent::SpeechEnded
        ]
    );
}
