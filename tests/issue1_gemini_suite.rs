//! Exercise the Live wire protocol with the real adapter and a loopback server.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    control::{
        Action, ControlHandle, ExecutionMode, PauseCause, ResultMsg, SessionEvent, SessionState,
        Update, start_control,
    },
    desktop::{
        DesktopBackend, InputEvent, InputKind, InputSource, MouseButton, NormPoint, Observation,
        PointerState, Rect,
    },
    models::{
        Brain, BrainEvent, BrainInput, Ctx, FrameDelivery, FrameRecipient, FrameView, Input,
        ModelBundle, ModelCapabilities, ModelError, NoopDecider, Output, ProfileConfig, Target,
        aggregate, brain, speech,
    },
};
use futures::{
    SinkExt, StreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

type Socket = WebSocketStream<TcpStream>;

async fn receive(socket: &mut Socket) -> Value {
    loop {
        let message = timeout(Duration::from_secs(15), socket.next())
            .await
            .expect("no response from Live adapter")
            .unwrap()
            .unwrap();
        if message.is_ping() {
            socket.flush().await.unwrap();
            continue;
        }
        return serde_json::from_slice(&message.into_data()).unwrap();
    }
}

async fn send(socket: &mut Socket, value: Value) {
    socket.send(Message::text(value.to_string())).await.unwrap();
}

async fn adapter() -> (TcpListener, Arc<dyn Brain>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = ProfileConfig {
        adapter: "gemini-live".into(),
        model: Some("fixture".into()),
        api_key_env: None,
        endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
        thinking: None,
        reasoning_effort: None,
        cache: None,
        timeout_secs: None,
        vision_max_edge: None,
        ..Default::default()
    };
    let brain = brain::build(&profile, Some("fixture")).unwrap();

    (listener, brain)
}

async fn live_setup(listener: &TcpListener) -> (Socket, Value) {
    let (stream, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = accept_async(stream).await.unwrap();
    let setup = receive(&mut socket).await["setup"].take();
    send(&mut socket, json!({"setupComplete":{}})).await;

    (socket, setup)
}

async fn handshake(listener: &TcpListener) -> (Socket, Value) {
    let (socket, mut setup) = live_setup(listener).await;
    (socket, setup["tools"][0]["functionDeclarations"].take())
}

fn live_context(session_id: &str) -> Ctx {
    Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: session_id.into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    }
}

struct Live {
    socket: Socket,
    input: UnboundedSender<BrainInput>,
    events: UnboundedReceiver<Result<BrainEvent, ModelError>>,
    declarations: Value,
}

// Observe the real adapter's receipts before Owner projects them into clean
// grounding evidence. Opening synchronously retains the Owner ExchangeContext.
struct ObservedBrain {
    inner: Arc<dyn Brain>,
    events: UnboundedSender<BrainEvent>,
    withheld: Option<UnboundedSender<Observation>>,
}

impl Brain for ObservedBrain {
    fn check_memory_reload(&self) -> Result<(), ModelError> {
        self.inner.check_memory_reload()
    }

    fn supports_pointing(&self) -> bool {
        self.inner.supports_pointing()
    }

    fn turn_timeout(&self) -> Option<Duration> {
        self.inner.turn_timeout()
    }

    fn retire_session<'a>(&'a self, session_id: &'a str) -> futures::future::BoxFuture<'a, ()> {
        self.inner.retire_session(session_id)
    }

    fn usage(&self) -> brain::Usage {
        self.inner.usage()
    }

    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let events = self.events.clone();
        let input = if let Some(withheld) = self.withheld.clone() {
            let mut expected = None;
            input
                .filter(move |item| {
                    if let BrainInput::ToolResult {
                        result: ResultMsg::Verified(evidence),
                        ..
                    } = item
                    {
                        expected = Some(evidence.observation_id);
                    }
                    let mut forward = true;
                    if let BrainInput::Observation { observation, .. } = item
                        && Some(observation.observation_id) == expected
                    {
                        let _ = withheld.unbounded_send(observation.clone());
                        forward = false;
                    }
                    futures::future::ready(forward)
                })
                .boxed()
        } else {
            input
        };
        self.inner
            .open(ctx, input)
            .inspect(move |event| {
                if let Ok(event) = event {
                    let _ = events.unbounded_send(event.clone());
                }
            })
            .boxed()
    }
}

fn observe_brain(inner: Arc<dyn Brain>) -> (Arc<dyn Brain>, UnboundedReceiver<BrainEvent>) {
    let (events, receiver) = unbounded();
    (
        Arc::new(ObservedBrain {
            inner,
            events,
            withheld: None,
        }),
        receiver,
    )
}

async fn observed_event(events: &mut UnboundedReceiver<BrainEvent>) -> BrainEvent {
    timeout(Duration::from_secs(3), events.next())
        .await
        .unwrap()
        .unwrap()
}

async fn frame_receipt(
    events: &mut UnboundedReceiver<BrainEvent>,
    view: FrameView,
) -> FrameDelivery {
    let BrainEvent::FrameReceipt { epoch, delivery } = observed_event(events).await else {
        panic!("expected a {view:?} frame receipt");
    };
    assert_eq!(delivery.view, view);
    let FrameRecipient::Inference(exchange) = delivery.recipient else {
        panic!("expected an inference receipt");
    };
    assert_eq!(exchange.connection_id, epoch.connection_id);
    assert_eq!(exchange.prompt_epoch, epoch.prompt_epoch);
    delivery
}

impl Live {
    async fn open() -> Self {
        Self::open_with_context(live_context("test")).await.0
    }

    async fn open_with_context(ctx: Ctx) -> (Self, TcpListener) {
        let (listener, brain) = adapter().await;
        let (input, rx) = unbounded();
        let (tx, events) = unbounded();
        let mut output = brain.open(ctx, rx.boxed());
        tokio::spawn(async move {
            while let Some(event) = output.next().await {
                if tx.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
        let (socket, declarations) = handshake(&listener).await;
        (
            Self {
                socket,
                input,
                events,
                declarations,
            },
            listener,
        )
    }

    async fn call(&mut self, id: &str, name: &str, args: Value) {
        send(
            &mut self.socket,
            json!({"toolCall":{"functionCalls":[{"id":id,"name":name,"args":args}]}}),
        )
        .await;
    }

    async fn rejected(&mut self, name: &str, args: Value, reason: &str) {
        self.call("retry", name, args).await;
        let reply = receive(&mut self.socket).await;
        let response = &reply["toolResponse"]["functionResponses"][0];
        assert_eq!(response["id"], "retry");
        assert_eq!(response["name"], name);
        let error = response["response"]["error"].as_str().unwrap();
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("PRIVATE"));
    }

    async fn accepted(&mut self, name: &str, args: Value, seq: u64) -> Update {
        self.call("retry", name, args).await;
        let BrainEvent::Update { envelope, update } = self.events.next().await.unwrap().unwrap()
        else {
            panic!("expected a corrected tool call");
        };
        assert_eq!(envelope.command_id, "retry");
        assert_eq!(envelope.seq, seq);
        self.input
            .unbounded_send(BrainInput::ToolResult {
                command_id: envelope.command_id,
                result: ResultMsg::Failed("fixture".into()),
            })
            .unwrap();
        let reply = receive(&mut self.socket).await;
        let response = &reply["toolResponse"]["functionResponses"][0];
        assert_eq!(response["id"], "retry");
        assert_eq!(response["name"], name);
        assert_eq!(response["response"]["result"]["status"], "failed");
        update
    }
}

#[tokio::test]
async fn live_rejects_out_of_range_click_then_runs_a_correction_on_the_same_socket() {
    let mut live = Live::open().await;
    live.rejected(
        "click",
        json!({"target":{"point":{"x":925,"y":20}}}),
        "[0,1]",
    )
    .await;
    assert_eq!(
        live.accepted(
            "click",
            json!({"target":{"point":{"x":0.925,"y":0.02}},"count":1.0}),
            1
        )
        .await,
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.925, y: 0.02 }),
            button: MouseButton::Left,
            count: 1,
        })
    );
    send(
        &mut live.socket,
        json!({"serverContent":{"turnComplete":true}}),
    )
    .await;
    assert_eq!(
        live.events.next().await.unwrap().unwrap(),
        BrainEvent::Finished
    );
}

#[tokio::test]
async fn live_accepts_exact_integral_numbers_and_unambiguous_queries() {
    let mut live = Live::open().await;
    assert_eq!(
        live.accepted(
            "box",
            json!({"bounds":{"x":-5.0,"y":0,"width":8.0,"height":1}}),
            1
        )
        .await,
        Update::Ready(Action::Box {
            bounds: Rect {
                x: -5,
                y: 0,
                width: 8,
                height: 1
            }
        })
    );
    assert_eq!(
        live.accepted("scroll", json!({"target":"Confirm","delta":-2.0}), 2)
            .await,
        Update::Ready(Action::Scroll {
            target: Target::Query("Confirm".into()),
            delta: -2
        })
    );
    assert_eq!(
        live.accepted("wait", json!({"ms":10.0}), 3).await,
        Update::Ready(Action::Wait(Duration::from_millis(10)))
    );
    assert_eq!(
        live.accepted(
            "click",
            json!({"target":{"query":"Ok"},"button":null,"count":null}),
            4
        )
        .await,
        Update::Ready(Action::Click {
            target: Target::Query("Ok".into()),
            button: MouseButton::Left,
            count: 1,
        })
    );
    assert_eq!(
        live.accepted("inspect", json!({"target":null}), 5).await,
        Update::Ready(Action::Inspect { target: None })
    );
}

#[tokio::test]
async fn live_declares_normalized_points_pixel_bounds_and_integer_constraints() {
    let live = Live::open().await;
    let properties = |name: &str| {
        &live
            .declarations
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()["parameters"]["properties"]
    };
    let click = properties("click");
    assert_eq!(click["count"]["minimum"], 1);
    assert_eq!(click["count"]["maximum"], 255);
    assert!(click["target"].get("minProperties").is_none());
    assert!(click["target"].get("maxProperties").is_none());
    let point = &click["target"]["properties"]["point"];
    for axis in ["x", "y"] {
        assert_eq!(point["properties"][axis]["minimum"], 0);
        assert_eq!(point["properties"][axis]["maximum"], 1);
    }
    assert_eq!(point, &properties("circle")["center"]);
    assert_eq!(
        properties("box")["bounds"]["properties"]["width"]["minimum"],
        1
    );
    assert_eq!(properties("wait")["ms"]["minimum"], 0);
    assert!(properties("key")["chord"].get("minItems").is_none());
    assert!(
        properties("semantic_action")["intent"]
            .get("minLength")
            .is_none()
    );
    assert_eq!(properties("semantic_action")["target"]["type"], "string");
}

#[tokio::test]
async fn live_only_counts_consecutive_bad_calls_and_stops_before_the_third_correction() {
    let mut live = Live::open().await;
    live.rejected("key", json!({"chord":"Alt+F4"}), "array")
        .await;
    live.rejected(
        "click",
        json!({"target":{"x":0,"y":1,"query":"Send"}}),
        "point",
    )
    .await;
    assert_eq!(
        live.accepted("key", json!({"chord":["Alt","F4"]}), 1).await,
        Update::Ready(Action::Key {
            chord: vec!["Alt".into(), "F4".into()]
        })
    );
    for _ in 0..2 {
        live.rejected("click", json!({"target":"button","count":0}), "[1,255]")
            .await;
    }
    live.call("retry", "click", json!({"target":"button","count":0}))
        .await;
    assert!(
        matches!(live.events.next().await, Some(Err(ModelError::Protocol(reason)))
        if reason.contains("3 consecutive"))
    );
    assert!(!matches!(live.socket.next().await, Some(Ok(frame)) if frame.is_text()));
    assert!(live.events.next().await.is_none());
}

#[tokio::test]
async fn spending_limit_blocks_gemini_text_audio_and_encoded_video() {
    use deskdive::desktop::DesktopBackend;
    let frame = support::Harness::default()
        .observe(Default::default())
        .await
        .unwrap();
    for input in [
        BrainInput::Text("hello".into()),
        BrainInput::Audio(vec![1, -1]),
        BrainInput::Observation {
            observation: frame,
            scene_revision: 1,
        },
    ] {
        let mut ctx = live_context("budget");
        ctx.budget = Some(deskdive::models::BudgetGuard::new(|| true));
        let (mut live, _listener) = Live::open_with_context(ctx).await;
        live.input.unbounded_send(input).unwrap();
        let packet = timeout(Duration::from_secs(3), live.socket.next())
            .await
            .unwrap();
        assert!(!matches!(packet, Some(Ok(frame)) if frame.is_text()));
        assert!(
            matches!(live.events.next().await, Some(Err(ModelError::Unavailable(message))) if message == "Session spending limit reached")
        );
    }
}

#[tokio::test]
async fn spending_limit_stops_gemini_results_and_schema_feedback() {
    use std::sync::atomic::{AtomicBool, Ordering};

    for correction in [false, true] {
        let spent = Arc::new(AtomicBool::new(false));
        let meter = spent.clone();
        let mut ctx = live_context("budget");
        ctx.budget = Some(deskdive::models::BudgetGuard::new(move || {
            meter.load(Ordering::SeqCst)
        }));
        let (mut live, _listener) = Live::open_with_context(ctx).await;
        if correction {
            spent.store(true, Ordering::SeqCst);
            live.call("invalid", "click", json!({"target":"button","count":0}))
                .await;
        } else {
            live.call("check", "inspect", json!({})).await;
            assert!(matches!(
                live.events.next().await,
                Some(Ok(BrainEvent::Update { .. }))
            ));
            spent.store(true, Ordering::SeqCst);
            live.input
                .unbounded_send(BrainInput::ToolResult {
                    command_id: "check".into(),
                    result: ResultMsg::Planned {
                        observation_id: 3,
                        preview: None,
                    },
                })
                .unwrap();
        }
        let packet = timeout(Duration::from_secs(3), live.socket.next())
            .await
            .unwrap();
        assert!(!matches!(packet, Some(Ok(frame)) if frame.is_text()));
        assert!(
            matches!(live.events.next().await, Some(Err(ModelError::Unavailable(message))) if message == "Session spending limit reached")
        );
    }
}

#[tokio::test]
async fn live_rejects_the_whole_malformed_batch_and_reserves_no_ids() {
    let mut live = Live::open().await;
    send(
        &mut live.socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"retry","name":"text","args":{"text":"must not run"}},
            {"id":"bad","name":"drag","args":{"from":"handle","to":{"point":{"x":1,"y":1.01}}}}
        ]}}),
    )
    .await;
    let reply = receive(&mut live.socket).await;
    let responses = reply["toolResponse"]["functionResponses"]
        .as_array()
        .unwrap();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["id"], "retry");
    assert!(
        responses[0]["response"]["error"]
            .as_str()
            .unwrap()
            .contains("Skipped")
    );
    assert_eq!(responses[1]["id"], "bad");
    assert!(
        responses[1]["response"]["error"]
            .as_str()
            .unwrap()
            .contains("to.point.y")
    );
    send(
        &mut live.socket,
        json!({"toolCallCancellation":{"ids":["bad","retry"]}}),
    )
    .await;
    assert_eq!(
        live.accepted("inspect", json!({}), 1).await,
        Update::Ready(Action::Inspect { target: None })
    );
}

#[tokio::test]
async fn live_duplicate_ids_still_fail_closed_before_any_update() {
    let mut live = Live::open().await;
    send(
        &mut live.socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"one","name":"clear"},{"id":"one","name":"stop"}
        ]}}),
    )
    .await;
    assert!(
        matches!(live.events.next().await, Some(Err(ModelError::Protocol(reason)))
        if reason.contains("Duplicate"))
    );
}

#[tokio::test]
async fn malformed_arguments_point_to_the_field_and_never_consume_a_sequence_number() {
    let mut live = Live::open().await;
    let cases = [
        ("move", json!({"target":"  "}), "query"),
        (
            "move",
            json!({"target":{"point":{"x":-0.01,"y":0}}}),
            "target.point.x",
        ),
        (
            "click",
            json!({"target":{"query":"ok","point":{"x":1,"y":1}}}),
            "exactly one",
        ),
        ("click", json!({"target":"ok","button":"PRIVATE"}), "button"),
        (
            "click",
            json!({"target":"ok","button":{"left":null}}),
            "button",
        ),
        ("click", json!({"target":"ok","count":256}), "[1,255]"),
        ("click", json!({"target":"ok","count":1.5}), "count"),
        (
            "scroll",
            json!({"target":"ok","delta":2147483648_i64}),
            "delta",
        ),
        ("key", json!({"chord":["Alt","  "]}), "chord"),
        ("key", json!({"chord":[]}), "chord"),
        ("wait", json!({"ms":-1}), "ms"),
        ("wait", json!({"ms":0.01}), "ms"),
        ("wait", json!({"ms":"123"}), "ms"),
        (
            "circle",
            json!({"center":{"x":0,"y":0},"radius_px":0}),
            "radius_px",
        ),
        (
            "box",
            json!({"bounds":{"x":-1,"y":0,"width":0,"height":2}}),
            "width",
        ),
        (
            "box",
            json!({"bounds":{"x":0.3,"y":0,"width":1,"height":2}}),
            "bounds.x",
        ),
        (
            "arrow",
            json!({"from":{"x":0,"y":1},"to":{"x":0,"y":2}}),
            "to.y",
        ),
        (
            "label",
            json!({"at":{"x":"PRIVATE","y":0},"text":"PRIVATE"}),
            "at.x",
        ),
        (
            "semantic_action",
            json!({"intent":"focus_window","target":"PRIVATE"}),
            "expected_effect",
        ),
        (
            "semantic_action",
            json!({"intent":"focus_window","target":{"query":"PRIVATE"},"expected_effect":"focused"}),
            "target",
        ),
        ("text", json!(["PRIVATE"]), "object"),
        ("unknown", json!({}), "declared"),
    ];
    for (i, (name, args, hint)) in cases.into_iter().enumerate() {
        live.rejected(name, args, hint).await;
        assert_eq!(
            live.accepted("clear", json!({}), i as u64 + 1).await,
            Update::Ready(Action::Clear)
        );
    }
}

#[tokio::test]
async fn rejected_tool_warnings_include_field_diagnostics_without_private_payloads() {
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let mut live = Live::open().await;
    live.rejected(
        "label",
        json!({
            "at":{"x":900,"y":0.5},
            "text":"PRIVATE label",
            "PRIVATE key":{"data":"QUJD".repeat(4096)}
        }),
        "at.x",
    )
    .await;
    live.rejected(
        "click",
        json!({
            "target":{"query":"PRIVATE query"},
            "button":"PRIVATE value"
        }),
        "button",
    )
    .await;

    let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(!output.contains("PRIVATE") && !output.contains("QUJD"));
    for count in ["field_count=3", "field_count=2"] {
        assert!(
            output.lines().any(|line| {
                line.contains("WARN")
                    && line.contains("tool_rejected")
                    && line.contains("category=\"desktop\"")
                    && line.contains("tool_code=\"INVALID_TOOL_ARGUMENTS\"")
                    && line.ends_with(count)
            }),
            "{output:?}"
        );
    }
}

async fn duplex() -> (Arc<support::Harness>, ControlHandle, Socket) {
    let (listener, brain) = adapter().await;
    duplex_with_adapter(&listener, brain).await
}

async fn duplex_with_adapter(
    listener: &TcpListener,
    brain: Arc<dyn Brain>,
) -> (Arc<support::Harness>, ControlHandle, Socket) {
    let io = Arc::new(support::Harness::default());
    let passthrough = ProfileConfig {
        adapter: "passthrough".into(),
        model: None,
        api_key_env: None,
        endpoint: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
        timeout_secs: None,
        vision_max_edge: None,
        ..Default::default()
    };
    let control = start_control(
        support::config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain,
            speech: speech::build(&passthrough, None).unwrap(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: ModelCapabilities {
                speech_input: true,
                brain_audio_input: true,
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![2_048; 4_800]).unwrap();
    let (mut socket, _) = handshake(listener).await;
    assert!(receive(&mut socket).await["realtimeInput"]["audio"].is_object());
    assert!(receive(&mut socket).await["realtimeInput"]["video"].is_object());
    (io, control, socket)
}

async fn pcm(io: &support::Harness, socket: &mut Socket, sample: i16) {
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![sample])
        .unwrap();
    assert_eq!(
        receive(socket).await["realtimeInput"]["audio"]["data"],
        STANDARD.encode(sample.to_le_bytes())
    );
}

#[tokio::test]
async fn duplex_correction_requires_local_confirm_then_barge_in_keeps_the_same_socket() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();

    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[{
            "id":"bad","name":"click","args":{"target":{"point":{"x":600,"y":800}}}
        }]}}),
    )
    .await;
    assert!(
        receive(&mut socket).await["toolResponse"]["functionResponses"][0]["response"]["error"]
            .is_string()
    );
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[{
            "id":"corrected","name":"click","args":{"target":"Delete"}
        }]}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::State(SessionState::Reviewing)
    ));
    let review = control.status().await.unwrap().review_id.unwrap();
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(click_confirm(&io, &control, review + 1).await.is_err());
    assert!(io.applied.lock().unwrap().is_empty());
    click_confirm(&io, &control, review).await.unwrap();
    let answer = receive(&mut socket).await;
    let response = &answer["toolResponse"]["functionResponses"][0];
    assert_eq!(response["id"], "corrected");
    assert_eq!(response["response"]["result"]["status"], "verified");
    assert_eq!(io.applied.lock().unwrap().len(), 1);

    let before = control.status().await.unwrap();
    let mut events = control.events().await.unwrap();
    pcm(&io, &mut socket, 10).await;
    send(&mut socket, json!({"serverContent":{"interrupted":true}})).await;
    // The interrupted reply can still end after the next utterance has begun.
    send(&mut socket, json!({"serverContent":{"turnComplete":true}})).await;
    send(
        &mut socket,
        json!({"serverContent":{"outputTranscription":{"text":"new turn"}}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::Text(text) if text == "new turn"
    ));
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.observation_id, None);
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    pcm(&io, &mut socket, 11).await;
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[{"id":"next","name":"inspect"}]}}),
    )
    .await;
    let response = receive(&mut socket).await;
    let call = &response["toolResponse"]["functionResponses"][0];
    assert_eq!(call["id"], "next");
    assert_eq!(call["response"]["result"]["status"], "executed");
    control.stop().await.unwrap();
}

#[tokio::test]
async fn live_tool_response_waits_for_the_clean_post_action_image() {
    use deskdive::{
        control::{CommandOrigin, Evidence},
        models::Verdict,
    };
    let mut ctx = live_context("post-action");
    ctx.command_origin = Some(CommandOrigin::LocalText);
    let (mut live, _) = Live::open_with_context(ctx).await;
    assert!(matches!(
        live.events.next().await,
        Some(Ok(BrainEvent::EpochStarted { .. }))
    ));
    let before = support::Harness::default()
        .observe(Default::default())
        .await
        .unwrap();
    let offer = |observation| BrainInput::Observation {
        observation,
        scene_revision: 3,
    };
    live.input
        .unbounded_send(BrainInput::Text("Click once".into()))
        .unwrap();
    assert_eq!(
        receive(&mut live.socket).await["realtimeInput"]["text"],
        "Click once"
    );
    live.input.unbounded_send(offer(before.clone())).unwrap();
    let initial = receive(&mut live.socket).await;
    assert!(initial["realtimeInput"]["video"].is_object());
    let Some(Ok(BrainEvent::FrameDelivery {
        epoch,
        delivery: deskdive::frame::FrameDelivery::Sent(id),
    })) = live.events.next().await
    else {
        panic!("expected a clean baseline");
    };
    assert_eq!(id, before.observation_id);
    live.call(
        "click-once",
        "click",
        json!({"target":{"point":{"x":0.2,"y":0.4}},"count":1}),
    )
    .await;
    assert!(
        matches!(live.events.next().await, Some(Ok(BrainEvent::Update { envelope, update: Update::Ready(Action::Click { count: 1, .. }) })) if envelope.command_id == "click-once")
    );
    let mut after = before.clone();
    after.observation_id += 1;
    after.frame = Arc::new(image::RgbaImage::from_pixel(64, 48, image::Rgba([255; 4])));
    live.input
        .unbounded_send(BrainInput::ToolResult {
            command_id: "click-once".into(),
            result: ResultMsg::Verified(Evidence {
                observation_id: after.observation_id,
                verdict: Verdict::Confirmed {
                    reason: "saved".into(),
                },
                elapsed: Duration::ZERO,
            }),
        })
        .unwrap();
    live.input.unbounded_send(offer(before)).unwrap();
    live.input
        .unbounded_send(BrainInput::Audio(vec![23]))
        .unwrap();
    assert_eq!(
        receive(&mut live.socket).await["realtimeInput"]["audio"]["data"],
        STANDARD.encode(23_i16.to_le_bytes())
    );
    assert!(
        timeout(Duration::from_millis(100), live.socket.next())
            .await
            .is_err()
    );
    assert!(live.events.try_recv().is_err());
    after.captured_at = Instant::now();
    let id = after.observation_id;
    live.input.unbounded_send(offer(after)).unwrap();
    let post_action = receive(&mut live.socket).await;
    assert!(post_action["realtimeInput"]["video"].is_object());
    assert_ne!(post_action, initial);
    assert_eq!(
        live.events.next().await.unwrap().unwrap(),
        BrainEvent::FrameDelivery {
            epoch,
            delivery: deskdive::frame::FrameDelivery::Sent(id)
        }
    );
    let packet = receive(&mut live.socket).await;
    let tool = &packet["toolResponse"]["functionResponses"][0];
    assert_eq!(tool["id"], "click-once");
    assert_eq!(tool["response"]["result"]["status"], "verified");
    assert!(tool["response"]["result"].get("frame_delivery").is_none());
    send(
        &mut live.socket,
        json!({"serverContent":{"turnComplete":true}}),
    )
    .await;
    assert_eq!(
        live.events.next().await.unwrap().unwrap(),
        BrainEvent::Finished
    );
    assert!(
        timeout(Duration::from_millis(80), live.socket.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn live_visual_timeout_reports_the_settled_click_without_a_second_dispatch() {
    let (listener, inner) = adapter().await;
    let (events, mut observed) = unbounded();
    let (withheld, mut withheld_frames) = unbounded();
    let brain = Arc::new(ObservedBrain {
        inner,
        events,
        withheld: Some(withheld),
    });
    let (io, owner, mut ws) = duplex_with_adapter(&listener, brain.clone()).await;
    assert!(matches!(
        observed_event(&mut observed).await,
        BrainEvent::EpochStarted { .. }
    ));
    let baseline = frame_receipt(&mut observed, FrameView::Clean).await;
    let mut state = owner.events().await.unwrap();
    send(
        &mut ws,
        json!({"toolCall":{"functionCalls":[{
            "id":"delete-once","name":"click","args":{"target":"Delete","count":1}
        }]}}),
    )
    .await;
    assert!(
        matches!(observed_event(&mut observed).await, BrainEvent::Update { envelope, update: Update::Ready(Action::Click { count: 1, .. }) } if envelope.command_id == "delete-once")
    );
    assert!(matches!(
        timeout(Duration::from_secs(2), state.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::State(SessionState::Reviewing)
    ));
    let review = owner.status().await.unwrap().review_id.unwrap();
    let ResultMsg::Verified(evidence) = click_confirm(&io, &owner, review).await.unwrap() else {
        panic!("expected a single verified dispatch");
    };
    let delayed = timeout(Duration::from_secs(2), withheld_frames.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delayed.observation_id, evidence.observation_id);
    assert_ne!(delayed.observation_id, baseline.source.observation_id.get());
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    // The next microphone write proves the adapter remains responsive while
    // the post-action observation is withheld.
    pcm(&io, &mut ws, 73).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(700)).await;
    tokio::time::resume();
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());
    assert!(observed.try_recv().is_err());
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(350)).await;
    tokio::time::resume();
    let packet = receive(&mut ws).await;
    let tool = &packet["toolResponse"]["functionResponses"][0];
    assert_eq!(tool["id"], "delete-once");
    let result = &tool["response"]["result"];
    assert_eq!(result["status"], "verified");
    assert_eq!(result["frame_delivery"], "frame_delivery_timeout");
    assert_eq!(result["retryable"], false);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert_eq!(brain.usage().retries, 0);
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    pcm(&io, &mut ws, 74).await;
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    assert_eq!(observed_event(&mut observed).await, BrainEvent::Finished);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn live_withdrawal_during_review_prevents_execution_on_confirm() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"review","name":"key","args":{"chord":["Delete"]}}
        ]}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::State(SessionState::Reviewing)
    ));
    let id = control.status().await.unwrap().review_id.unwrap();
    send(
        &mut socket,
        json!({"toolCallCancellation":{"ids":["review"]}}),
    )
    .await;
    // A diagnostic response proves the adapter read the preceding cancellation.
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"bad","name":"click","args":{}}
        ]}}),
    )
    .await;
    assert_eq!(
        receive(&mut socket).await["toolResponse"]["functionResponses"][0]["id"],
        "bad"
    );
    assert_eq!(control.status().await.unwrap().review_id, Some(id));
    let captures = io.captures.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        click_confirm(&io, &control, id).await.unwrap(),
        ResultMsg::Failed("Tool call cancelled before confirmation".into())
    );
    assert_eq!(
        io.captures.load(std::sync::atomic::Ordering::Relaxed),
        captures
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[tokio::test]
async fn wait_after_barge_in_gets_feedback_before_inspect_and_action() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    send(&mut socket, json!({"serverContent":{"interrupted":true}})).await;
    send(
        &mut socket,
        json!({"serverContent":{"outputTranscription":{"text":"next"}}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Text(s) if s == "next"
    ));
    assert_eq!(control.status().await.unwrap().observation_id, None);
    for (name, args) in [
        ("wait", json!({"ms":1})),
        ("inspect", json!({})),
        ("text", json!({"text":"once"})),
    ] {
        send(
            &mut socket,
            json!({"toolCall":{"functionCalls":[{"id":name,"name":name,"args":args}]}}),
        )
        .await;
        let response = timeout(Duration::from_secs(2), receive(&mut socket))
            .await
            .unwrap();
        let call = &response["toolResponse"]["functionResponses"][0];
        assert_eq!(call["id"], name, "{response}");
        assert_eq!(
            call["response"]["result"]["status"], "executed",
            "{response}"
        );
        if name != "text" {
            assert!(receive(&mut socket).await["realtimeInput"]["video"].is_object());
            io.pixel.store(255, std::sync::atomic::Ordering::Relaxed);
        }
    }
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    send(&mut socket, json!({"serverContent":{"turnComplete":true}})).await;
    wait_listening(&control).await;
    control.stop().await.unwrap();
}

#[tokio::test]
async fn live_redirect_preserves_the_original_deadline_on_the_same_mic_and_socket() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    let limit = support::config().model_timeout;
    tokio::time::pause();
    tokio::time::advance(limit - Duration::from_secs(5)).await;
    tokio::time::resume();
    pcm(&io, &mut socket, 101).await;
    send(&mut socket, json!({"serverContent":{"interrupted":true}})).await;
    send(
        &mut socket,
        json!({"serverContent":{"outputTranscription":{"text":"next"}}}),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Text(s) if s == "next"
    ));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(4)).await;
    tokio::time::resume();
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    pcm(&io, &mut socket, 102).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    assert!(
        matches!(timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap(), SessionEvent::Error(s) if s == ModelError::DeadlineExceeded.to_string())
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
}

async fn block_action(io: &support::Harness, socket: &mut Socket) {
    send(
        socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"job","name":"text","args":{"text":"slow"}}
        ]}}),
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    send(
        socket,
        json!({"serverContent":{"outputTranscription":{"text":"queued"}}}),
    )
    .await;
}

#[tokio::test]
async fn withdrawing_an_active_tool_keeps_its_queued_sibling_and_allows_rotation() {
    let (listener, io, handle) = routed_live().await;
    handle.command("abandoned request".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["text"].is_string());
    assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
    send(
        &mut ws,
        json!({"toolCall":{"functionCalls":[
            {"id":"a","name":"text","args":{"text":"slow"}},
            {"id":"b","name":"inspect","args":{}}
        ]}}),
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    send(&mut ws, json!({"toolCallCancellation":{"ids":["a"]}})).await;
    let reply = receive(&mut ws).await;
    let result = &reply["toolResponse"]["functionResponses"][0];
    assert_eq!(result["id"], "b", "{reply}");
    assert_eq!(result["response"]["result"]["status"], "executed");
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
    send(
        &mut ws,
        json!({"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":96000}}),
    )
    .await;
    wait_listening(&handle).await;
    let (_next, setup) = live_setup(&listener).await;
    assert!(!setup.to_string().contains("abandoned request"));
    handle.stop().await.unwrap();
}

#[tokio::test]
async fn live_tool_cancellation_preempts_a_blocked_job_without_answering_the_cancelled_id() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    block_action(&io, &mut socket).await;
    send(&mut socket, json!({"toolCallCancellation":{"ids":["job"]}})).await;
    send(
        &mut socket,
        json!({"toolCall":{"functionCalls":[{"id":"next","name":"inspect"}]}}),
    )
    .await;
    let response = receive(&mut socket).await;
    let call = &response["toolResponse"]["functionResponses"][0];
    assert_eq!(call["id"], "next");
    assert_eq!(call["response"]["result"]["status"], "executed");
    assert!(matches!(events.try_recv(), Ok(SessionEvent::Text(text)) if text == "queued"));
    assert!(events.try_recv().is_err());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_protocol_error_behind_queued_output_preempts_a_blocked_job() {
    let (io, control, mut socket) = duplex().await;
    let mut events = control.events().await.unwrap();
    block_action(&io, &mut socket).await;
    send(&mut socket, json!({"toolCall":{"functionCalls":[]}})).await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Error(s) if s.contains("nonempty functionCalls")
    ));
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn aggregate_distinguishes_typed_withdrawal_from_ordinary_cancellation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = aggregate::build(
        &ProfileConfig {
            adapter: "aggregate".into(),
            model: None,
            api_key_env: None,
            endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
            thinking: None,
            reasoning_effort: None,
            cache: None,
            timeout_secs: None,
            vision_max_edge: None,
            ..Default::default()
        },
        Some("fixture"),
    )
    .unwrap();
    let io = Arc::new(support::Harness::default());
    let control = start_control(support::config(), io.clone(), io.clone(), None, gateway)
        .await
        .unwrap();
    control.command("go".into()).await.unwrap();
    let (stream, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = accept_async(stream).await.unwrap();
    assert_eq!(receive(&mut socket).await["input"]["type"], "text");
    assert_eq!(receive(&mut socket).await["input"]["type"], "observation");
    let mut events = control.events().await.unwrap();
    let header = support::envelope(&control.status().await.unwrap());
    send(
        &mut socket,
        json!({
            "type":"update", "envelope":header,
            "update":Update::Ready(Action::Text("slow".into()))
        }),
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let token = io.tokens.lock().unwrap()[0].clone();
    send(
        &mut socket,
        json!({
            "type":"tool_withdrawn", "command_id":header.command_id, "turn_id":1,
        }),
    )
    .await;
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    // A targeted withdrawal leaves the original generation and scene intact.
    let cancel = header;
    send(
        &mut socket,
        json!({
            "type":"update", "envelope":cancel,
            "update":Update::Cancelled("abort".into())
        }),
    )
    .await;
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::State(SessionState::Paused)
    ));
}

#[tokio::test]
async fn aggregate_owner_accepts_only_matching_frame_acks_and_distinguishes_pointing_views() {
    use deskdive::{host::ClientId, models::LifecycleCapabilities};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut gateway = aggregate::build_with_lifecycle(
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
    let (brain, mut receipts) = observe_brain(gateway.brain);
    gateway.brain = brain.clone();
    let io = Arc::new(support::Harness::default());
    let mut source = io.observe(Default::default()).await.unwrap();
    source.pointer = Some(PointerState {
        point: NormPoint { x: 0.25, y: 0.5 },
        left: false,
        right: false,
        scroll: 0,
    });
    io.observations.lock().unwrap().push_back(source.clone());
    let mut config = support::config();
    config.conversational_pointing = true;
    let owner = start_control(config, io.clone(), io.clone(), None, gateway)
        .await
        .unwrap();
    owner.command("Describe this window".into()).await.unwrap();
    let (tcp, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut ws = accept_async(tcp).await.unwrap();
    let install = receive(&mut ws).await["input"].take();
    assert_eq!(install["type"], "install_snapshot");
    assert_eq!(install["live"]["objective"], "Describe this window");
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    assert!(receipts.try_recv().is_err());
    send(&mut ws, json!({"type":"installed","epoch":install["epoch"],"context_revision":install["context_revision"]})).await;
    assert!(matches!(
        observed_event(&mut receipts).await,
        BrainEvent::EpochStarted { .. }
    ));
    assert_eq!(
        receive(&mut ws).await["input"]["text"],
        "Describe this window"
    );
    let clean = receive(&mut ws).await["input"].take();
    assert_eq!(clean["type"], "observation");
    let delivery: FrameDelivery = serde_json::from_value(clean["delivery"].clone()).unwrap();
    assert_eq!(delivery.view, FrameView::Clean);
    assert_eq!(
        delivery.source.observation_id.get(),
        owner.status().await.unwrap().observation_id.unwrap()
    );
    let mut foreign = delivery;
    foreign.recipient = FrameRecipient::FrameTap(ClientId(uuid::Uuid::nil()));
    send(&mut ws, json!({"type":"frame_delivery","delivery":foreign})).await;
    assert!(
        timeout(Duration::from_millis(80), receipts.next())
            .await
            .is_err()
    );
    send(
        &mut ws,
        json!({"type":"frame_delivery","delivery":delivery}),
    )
    .await;
    assert_eq!(
        frame_receipt(&mut receipts, FrameView::Clean).await,
        delivery
    );
    let mut events = owner.events().await.unwrap();
    send(&mut ws, json!({"type":"text_delta","text":"ready"})).await;
    assert_eq!(
        observed_event(&mut receipts).await,
        BrainEvent::TextDelta("ready".into())
    );
    assert!(
        matches!(timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap(), SessionEvent::Text(s) if s == "ready")
    );
    let before = owner.status().await.unwrap();
    let original = source.frame.as_raw().clone();

    io.physical(f8(true));
    let marked = receive(&mut ws).await["input"].take();
    assert_eq!(marked["type"], "pointing");
    assert_ne!(marked["observation"]["jpeg"], clean["observation"]["jpeg"]);
    let mark: FrameDelivery = serde_json::from_value(marked["delivery"].clone()).unwrap();
    assert_eq!(mark.source, delivery.source);
    assert_eq!(mark.recipient, delivery.recipient);
    assert_eq!(mark.view, FrameView::Decorated);
    // Releasing F8 while the decorated write is unacknowledged must not
    // fabricate its receipt or advance the pending frame's sequence.
    io.physical(f8(false));
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    assert!(receipts.try_recv().is_err());
    send(&mut ws, json!({"type":"frame_delivery","delivery":mark})).await;
    assert_eq!(
        frame_receipt(&mut receipts, FrameView::Decorated).await,
        mark
    );
    let replacement = receive(&mut ws).await["input"].take();
    assert_eq!(replacement["type"], "pointing");
    assert_eq!(
        replacement["observation"]["jpeg"],
        clean["observation"]["jpeg"]
    );
    let clear: FrameDelivery = serde_json::from_value(replacement["delivery"].clone()).unwrap();
    assert_eq!(clear.source, delivery.source);
    assert_eq!(clear.recipient, delivery.recipient);
    assert_eq!(clear.view, FrameView::CleanPostPointing);
    assert!(
        delivery.frame.sequence < mark.frame.sequence && mark.frame.sequence < clear.frame.sequence
    );
    send(&mut ws, json!({"type":"frame_delivery","delivery":mark})).await;
    assert!(
        timeout(Duration::from_millis(80), receipts.next())
            .await
            .is_err()
    );
    send(&mut ws, json!({"type":"frame_delivery","delivery":clear})).await;
    assert_eq!(
        frame_receipt(&mut receipts, FrameView::CleanPostPointing).await,
        clear
    );
    assert_eq!(brain.usage().images_sent, 3);
    assert_eq!(source.frame.as_raw(), &original);
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(owner.status().await.unwrap(), before);
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn live_scroll_requires_whole_nonzero_wheel_ticks_in_range() {
    let mut live = Live::open().await;
    let tools = live.declarations.as_array().unwrap();
    assert!(tools.iter().all(|t| {
        t["parameters"]["properties"]
            .get("finish_on_success")
            .is_none()
    }));
    let scroll = tools.iter().find(|t| t["name"] == "scroll").unwrap();
    assert_eq!(
        scroll["parameters"]["properties"]["delta"],
        json!({"type":"integer","minimum":-20,"maximum":20})
    );
    let args = |delta: Value| json!({"target":"Page","delta":delta});
    // Successful calls reset the consecutive malformed-call limit.
    for (seq, bad, good, expected) in [
        (1, vec![json!(0), json!(-21)], json!(-20), -20),
        (2, vec![json!(21), json!(2147483648_i64)], json!(20), 20),
        (3, vec![json!(1.5)], json!(-2.0), -2),
    ] {
        for delta in bad {
            live.rejected("scroll", args(delta), "delta").await;
        }
        assert!(
            matches!(live.accepted("scroll",args(good),seq).await,Update::Ready(Action::Scroll{delta,..}) if delta==expected)
        );
    }
}

async fn click_confirm(
    io: &support::Harness,
    control: &ControlHandle,
    id: u64,
) -> Result<ResultMsg, Arc<deskdive::control::ControlError>> {
    let mut outcomes = control.review_outcomes();
    io.confirm(id);
    let (attempt, result) = tokio::time::timeout(Duration::from_secs(3), outcomes.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attempt, id);
    result
}

#[tokio::test]
async fn guide_restricts_live_tools_and_accounts_for_terminal_usage() {
    let (listener, brain) = adapter().await;
    let (_input, rx) = unbounded();
    let ctx = Ctx {
        budget: None,
        execution_mode: deskdive::control::ExecutionMode::Guide,
        command_origin: None,
        memory: Default::default(),
        session_id: "guide".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    };
    let mut events = brain.open(ctx, rx.boxed());
    let server = async {
        let (mut ws, tools) = handshake(&listener).await;
        let names: Vec<_> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"observe") && names.contains(&"annotate") && !names.contains(&"click")
        );
        send(
            &mut ws,
            json!({"toolCall":{"functionCalls":[{"id":"x","name":"text","args":{"text":"no"}}]}}),
        )
        .await;
        assert!(
            receive(&mut ws).await["toolResponse"]["functionResponses"][0]["response"]["error"]
                .is_string()
        );
        send(&mut ws,json!({"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":11,"promptTokensDetails":[{"modality":"AUDIO","tokenCount":4},{"modality":"IMAGE","tokenCount":7}],"responseTokenCount":5,"responseTokensDetails":[{"modality":"AUDIO","tokenCount":5}]}})).await;
    };
    let client = async {
        assert!(matches!(
            events.next().await.unwrap().unwrap(),
            BrainEvent::EpochStarted { .. }
        ));
        assert_eq!(events.next().await.unwrap().unwrap(), BrainEvent::Finished);
    };
    tokio::join!(server, client);
    let usage = brain.usage();
    assert_eq!(usage.retries, 1);
    assert_eq!(
        (
            usage.input_tokens,
            usage.audio_input_tokens,
            usage.image_input_tokens,
            usage.audio_output_tokens
        ),
        (11, 4, 7, 5)
    );
}

#[tokio::test]
async fn live_local_eviction_reuses_the_socket_until_one_granted_go_away() {
    use brain::{EpochRotation, history::EpochRotationReason};
    let mut ctx = live_context("compaction");
    ctx.execution_mode = deskdive::control::ExecutionMode::Guide;
    let (mut live, listener) = Live::open_with_context(ctx).await;
    let Some(Ok(BrainEvent::EpochStarted {
        connection_id,
        prompt_epoch,
    })) = live.events.next().await
    else {
        panic!("expected an initial epoch");
    };
    for question in ["first", "second"] {
        let prompt = format!("{question} {}", "x".repeat(500));
        live.input
            .unbounded_send(BrainInput::Text(prompt.clone()))
            .unwrap();
        assert_eq!(
            receive(&mut live.socket).await["realtimeInput"]["text"],
            prompt
        );
        let answer = "y".repeat(500);
        send(
            &mut live.socket,
            json!({"serverContent":{"outputTranscription":{"text":answer},"turnComplete":true}}),
        )
        .await;
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::TextDelta(answer)
        );
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::Finished
        );
    }
    assert!(
        timeout(Duration::from_millis(100), live.events.next())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    live.input
        .unbounded_send(BrainInput::Text("draining question".into()))
        .unwrap();
    assert_eq!(
        receive(&mut live.socket).await["realtimeInput"]["text"],
        "draining question"
    );
    let expected = EpochRotation {
        connection_id,
        prompt_epoch,
        reason: EpochRotationReason::ContextBudget,
    };
    send(&mut live.socket, json!({"goAway":{"timeLeft":"20s"}})).await;
    send(&mut live.socket, json!({"goAway":{"timeLeft":"19s"}})).await;
    // A grant before the active response drains has no effect.
    live.input
        .unbounded_send(BrainInput::RotateEpoch(expected))
        .unwrap();
    assert!(
        timeout(Duration::from_millis(100), live.events.next())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    send(&mut live.socket, json!({"serverContent":{"outputTranscription":{"text":"drained answer"},"turnComplete":true}})).await;
    assert_eq!(
        live.events.next().await.unwrap().unwrap(),
        BrainEvent::TextDelta("drained answer".into())
    );
    assert_eq!(
        live.events.next().await.unwrap().unwrap(),
        BrainEvent::Finished
    );
    let Some(Ok(BrainEvent::BarrierReady(rotation))) =
        timeout(Duration::from_secs(2), live.events.next())
            .await
            .unwrap()
    else {
        panic!("expected the drained GoAway barrier");
    };
    assert_eq!(rotation, expected);
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    live.input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let (mut next, setup) = live_setup(&listener).await;
    let prefix = setup["systemInstruction"].to_string();
    assert!(prefix.contains("second") && !prefix.contains("first"));
    assert!(prefix.contains("draining question") && prefix.contains("drained answer"));
    let Some(Ok(BrainEvent::EpochStarted {
        connection_id: next_id,
        prompt_epoch: next_epoch,
    })) = live.events.next().await
    else {
        panic!("expected one replacement epoch");
    };
    assert_ne!(next_id, connection_id);
    assert_eq!(next_epoch.0, prompt_epoch.0 + 1);
    assert!(
        timeout(Duration::from_secs(2), live.socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_close()
    );
    live.input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    live.input
        .unbounded_send(BrainInput::Text("continue".into()))
        .unwrap();
    assert_eq!(
        receive(&mut next).await["realtimeInput"]["text"],
        "continue"
    );
    send(&mut next, json!({"serverContent":{"turnComplete":true}})).await;
    assert_eq!(
        live.events.next().await.unwrap().unwrap(),
        BrainEvent::Finished
    );
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(100), live.events.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn withdrawing_one_sibling_discards_the_whole_staged_turn_before_rotation() {
    let mut ctx = live_context("withdrawal");
    ctx.execution_mode = deskdive::control::ExecutionMode::Guide;
    let (mut live, listener) = Live::open_with_context(ctx).await;
    assert!(matches!(
        live.events.next().await,
        Some(Ok(BrainEvent::EpochStarted { .. }))
    ));
    live.input
        .unbounded_send(BrainInput::Text("abandoned instruction".into()))
        .unwrap();
    assert_eq!(
        receive(&mut live.socket).await["realtimeInput"]["text"],
        "abandoned instruction"
    );
    send(
        &mut live.socket,
        json!({"toolCall":{"functionCalls":[
            {"id":"a","name":"observe","args":{}},
            {"id":"b","name":"observe","args":{}}
        ]}}),
    )
    .await;
    for id in ["a", "b"] {
        assert!(
            matches!(live.events.next().await, Some(Ok(BrainEvent::Update { envelope, .. })) if envelope.command_id == id)
        );
    }
    live.input
        .unbounded_send(BrainInput::ToolResult {
            command_id: "a".into(),
            result: ResultMsg::Planned {
                observation_id: 7,
                preview: None,
            },
        })
        .unwrap();
    assert_eq!(
        receive(&mut live.socket).await["toolResponse"]["functionResponses"][0]["id"],
        "a"
    );
    send(
        &mut live.socket,
        json!({"toolCallCancellation":{"ids":["b"]}}),
    )
    .await;
    assert!(
        matches!(live.events.next().await, Some(Ok(BrainEvent::ToolWithdrawn { command_id, .. })) if command_id == "b")
    );
    for answer in ["abandoned answer", "fresh answer"] {
        send(
            &mut live.socket,
            json!({"serverContent":{"outputTranscription":{"text":answer},"turnComplete":true}}),
        )
        .await;
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::TextDelta(answer.into())
        );
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::Finished
        );
    }
    send(
        &mut live.socket,
        json!({"usageMetadata":{"promptTokenCount":96000}}),
    )
    .await;
    let BrainEvent::BarrierReady(rotation) = live.events.next().await.unwrap().unwrap() else {
        panic!()
    };
    live.input
        .unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let (_new, setup) = live_setup(&listener).await;
    let instructions = setup["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap();
    assert!(instructions.contains("fresh answer"), "{instructions}");
    assert!(
        !instructions.contains("abandoned") && !instructions.contains("planned"),
        "{instructions}"
    );
}

#[tokio::test]
async fn live_commits_frame_then_drains_before_replacing_the_prefix() {
    use deskdive::{
        config::EpochSnapshot,
        control::ExecutionMode,
        frame::FrameDelivery,
        models::brain::{
            EpochRotation,
            history::{AnchorKind, EpochRotationReason, PinnedAnchors},
        },
    };
    let (listener, brain) = adapter().await;
    let (tx, rx) = unbounded();
    // The first upload exhausts the budget. Flush and rotation must still work.
    let meter = brain.clone();
    let ctx = Ctx {
        budget: Some(deskdive::models::BudgetGuard::new(move || {
            meter.usage().images_sent > 0
        })),
        execution_mode: ExecutionMode::Guide,
        command_origin: None,
        memory: Default::default(),
        session_id: "rotate".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(20),
        cancellation_token: Default::default(),
    };
    let mut stream = brain.open(ctx.clone(), rx.boxed());
    let (out, mut events) = unbounded();
    tokio::spawn(async move {
        while let Some(e) = stream.next().await {
            if out.unbounded_send(e).is_err() {
                break;
            }
        }
    });
    let (mut old, _) = handshake(&listener).await;
    let BrainEvent::EpochStarted {
        connection_id,
        prompt_epoch,
    } = events.next().await.unwrap().unwrap()
    else {
        panic!()
    };
    let rotation = EpochRotation {
        connection_id,
        prompt_epoch,
        reason: EpochRotationReason::ModeChanged,
    };
    let mut seed = 1u32;
    let frame = image::RgbaImage::from_fn(1024, 1024, |_, _| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        image::Rgba(seed.to_le_bytes())
    });
    tx.unbounded_send(BrainInput::Observation {
        observation: deskdive::desktop::Observation {
            observation_id: 11,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1024,
                height: 1024,
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        },
        scene_revision: 2,
    })
    .unwrap();
    tx.unbounded_send(BrainInput::Audio(vec![12])).unwrap();
    assert!(receive(&mut old).await["realtimeInput"]["audio"].is_object());
    let data = receive(&mut old).await["realtimeInput"]["video"]["data"].take();
    assert!(data.as_str().unwrap().len() <= 256 * 1024);
    assert_eq!(
        events.next().await.unwrap().unwrap(),
        BrainEvent::FrameDelivery {
            epoch: rotation.epoch(),
            delivery: FrameDelivery::Sent(11)
        }
    );
    let mut anchors = PinnedAnchors::default();
    anchors
        .pin(AnchorKind::Objective, "keep this objective")
        .unwrap();
    tx.unbounded_send(BrainInput::FlushEpoch {
        rotation,
        replacement: Arc::new(EpochSnapshot {
            execution_mode: ExecutionMode::Standard,
            anchors,
            summary: "folded history".into(),
            memory: None,
        }),
    })
    .unwrap();
    tx.unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), events.next())
            .await
            .is_err()
    );
    send(&mut old, json!({"serverContent":{"turnComplete":true}})).await;
    assert_eq!(events.next().await.unwrap().unwrap(), BrainEvent::Finished);
    assert_eq!(
        events.next().await.unwrap().unwrap(),
        BrainEvent::BarrierReady(rotation)
    );
    tx.unbounded_send(BrainInput::RotateEpoch(rotation))
        .unwrap();
    let mut new = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    let setup = receive(&mut new).await.to_string();
    for text in ["keep this objective", "folded history", "click"] {
        assert!(setup.contains(text));
    }
    send(&mut new, json!({"setupComplete":{}})).await;
    let BrainEvent::EpochStarted {
        connection_id: new_id,
        prompt_epoch: new_epoch,
    } = events.next().await.unwrap().unwrap()
    else {
        panic!()
    };
    assert_ne!(connection_id, new_id);
    assert_ne!(prompt_epoch, new_epoch);
    assert_eq!(brain.usage().rotations, 1);
    send(&mut new, json!({"serverContent":{"inputTranscription":{"text":"one more turn"},"turnComplete":true}})).await;
    assert_eq!(events.next().await.unwrap().unwrap(), BrainEvent::Finished);
    new.close(None).await.unwrap();
    assert!(events.next().await.is_none());

    // Reopen in the original Guide mode after the Standard epoch closed.
    let mut reopened = brain.open(ctx, futures::stream::pending().boxed());
    let ((_, setup), event) = tokio::join!(live_setup(&listener), reopened.next());
    assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
    let instructions = setup["systemInstruction"].to_string();
    for text in [
        "Guide the user",
        "keep this objective",
        "folded history",
        "one more turn",
    ] {
        assert!(instructions.contains(text), "{instructions}");
    }
}

async fn routed_live() -> (TcpListener, Arc<support::Harness>, ControlHandle) {
    routed_live_with_config(support::config()).await
}

async fn routed_live_with_config(
    config: deskdive::control::ControlConfig,
) -> (TcpListener, Arc<support::Harness>, ControlHandle) {
    use deskdive::models::routing::{RoutingConfig, build_models};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let routes = RoutingConfig::from_toml_str(&format!(
        r#"
        [routing]
        speech = "passthrough"
        brain = "test"
        motor = "direct"
        verify = "os"
        [profiles.test]
        adapter = "gemini-live"
        model = "fixture"
        api_key_env = "CARGO_PKG_NAME"
        endpoint = "ws://{}"
    "#,
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let io = Arc::new(support::Harness::default());
    let handle = start_control(
        config,
        io.clone(),
        io.clone(),
        Some(io.clone()),
        build_models(&routes).unwrap(),
    )
    .await
    .unwrap();
    (listener, io, handle)
}

#[tokio::test]
async fn owner_memory_reload_preserves_the_late_turn_once_with_empty_or_nonempty_history() {
    use deskdive::config::MemoryStore;
    const CHILD: &str = "DESKDIVE_TEST_LIVE_RELOAD_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "owner_memory_reload_preserves_the_late_turn_once_with_empty_or_nonempty_history",
                "--test-threads=1",
                "-q",
            ])
            .env(CHILD, dir.path())
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let store = MemoryStore::new(
        std::path::PathBuf::from(home).join(".config/deskdive"),
        &Default::default(),
    )
    .unwrap();
    for earlier in [false, true] {
        let initial = store
            .replace(store.load().unwrap().revision, "old reference")
            .unwrap();
        let mut config = support::config();
        config.memory.enabled = true;
        config.memory.snapshot = Some(initial);
        let (listener, _, owner) = routed_live_with_config(config).await;
        let first = if earlier {
            "earlier command"
        } else {
            "late command"
        };
        owner.command(first.into()).await.unwrap();
        let (mut ws, setup) = live_setup(&listener).await;
        assert!(
            setup["systemInstruction"]
                .to_string()
                .contains("old reference")
        );
        assert_eq!(receive(&mut ws).await["realtimeInput"]["text"], first);
        assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
        if earlier {
            send(&mut ws, json!({"serverContent":{"outputTranscription":{"text":"earlier answer"},"turnComplete":true}})).await;
            wait_listening(&owner).await;
            owner.command("late command".into()).await.unwrap();
            assert_eq!(
                receive(&mut ws).await["realtimeInput"]["text"],
                "late command"
            );
            assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
        }
        store
            .replace(store.load().unwrap().revision, "new reference")
            .unwrap();
        owner.reload_memory().await.unwrap();
        assert!(
            timeout(Duration::from_millis(80), listener.accept())
                .await
                .is_err()
        );
        send(&mut ws, json!({"serverContent":{"inputTranscription":{"text":"unrelated microphone transcript"},"outputTranscription":{"text":"late answer"},"turnComplete":true}})).await;
        wait_listening(&owner).await;
        let (_next, setup) = live_setup(&listener).await;
        let prefix = setup["systemInstruction"].to_string();
        assert!(prefix.contains("new reference") && !prefix.contains("old reference"));
        assert_eq!(prefix.matches("late command").count(), 1, "{prefix}");
        assert_eq!(prefix.matches("late answer").count(), 1, "{prefix}");
        assert!(
            !prefix.contains("unrelated microphone transcript"),
            "{prefix}"
        );
        assert_eq!(
            prefix.matches("earlier command").count(),
            usize::from(earlier)
        );
        assert_eq!(
            prefix.matches("earlier answer").count(),
            usize::from(earlier)
        );
        assert!(
            timeout(Duration::from_secs(3), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_close()
        );
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        owner.stop().await.unwrap();
    }
}

#[tokio::test]
async fn standalone_live_reload_splices_a_late_commit_once_even_with_an_empty_replacement() {
    use deskdive::{
        config::{EpochSnapshot, MemoryRevision, MemorySnapshot},
        models::brain::{EpochRotation, history::EpochRotationReason},
    };
    // Both paths are public Brain streams. Exercise the nonempty splice
    // first so the empty replacement is independently checked.
    for summary in ["user: earlier — assistant: earlier answer", ""] {
        let memory = |revision, text: &str| MemorySnapshot {
            profile: Default::default(),
            revision: MemoryRevision(revision),
            text: text.into(),
        };
        let mut ctx = live_context("standalone-reload");
        ctx.execution_mode = ExecutionMode::Guide;
        ctx.memory.enabled = true;
        ctx.memory.snapshot = Some(memory(1, "old reference"));
        let (mut live, listener) = Live::open_with_context(ctx).await;
        let Some(Ok(BrainEvent::EpochStarted {
            connection_id,
            prompt_epoch,
        })) = live.events.next().await
        else {
            panic!("expected an initial epoch");
        };
        let rotation = EpochRotation {
            connection_id,
            prompt_epoch,
            reason: EpochRotationReason::MemoryReloaded,
        };
        live.input
            .unbounded_send(BrainInput::Text("earlier".into()))
            .unwrap();
        assert_eq!(
            receive(&mut live.socket).await["realtimeInput"]["text"],
            "earlier"
        );
        send(&mut live.socket, json!({"serverContent":{"outputTranscription":{"text":"earlier answer"},"turnComplete":true}})).await;
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::TextDelta("earlier answer".into())
        );
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::Finished
        );
        live.input
            .unbounded_send(BrainInput::Text("late command".into()))
            .unwrap();
        assert_eq!(
            receive(&mut live.socket).await["realtimeInput"]["text"],
            "late command"
        );
        live.input
            .unbounded_send(BrainInput::FlushEpoch {
                rotation,
                replacement: Arc::new(EpochSnapshot {
                    execution_mode: ExecutionMode::Guide,
                    anchors: Default::default(),
                    summary: summary.into(),
                    memory: Some(memory(2, "new reference")),
                }),
            })
            .unwrap();
        live.input
            .unbounded_send(BrainInput::Audio(vec![42]))
            .unwrap();
        assert_eq!(
            receive(&mut live.socket).await["realtimeInput"]["audio"]["data"],
            STANDARD.encode(42_i16.to_le_bytes())
        );
        assert!(
            timeout(Duration::from_millis(80), listener.accept())
                .await
                .is_err()
        );
        send(&mut live.socket, json!({"serverContent":{"outputTranscription":{"text":"late answer"},"turnComplete":true}})).await;
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::TextDelta("late answer".into())
        );
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::Finished
        );
        assert_eq!(
            live.events.next().await.unwrap().unwrap(),
            BrainEvent::BarrierReady(rotation)
        );
        live.input
            .unbounded_send(BrainInput::RotateEpoch(rotation))
            .unwrap();
        let (_next, setup) = live_setup(&listener).await;
        let prefix = setup["systemInstruction"].to_string();
        assert!(prefix.contains("new reference") && !prefix.contains("old reference"));
        assert_eq!(prefix.matches("user: earlier").count(), 1, "{prefix}");
        assert_eq!(
            prefix.matches("late command").count(),
            1,
            "replacement {summary:?}: {prefix}"
        );
        assert_eq!(prefix.matches("late answer").count(), 1, "{prefix}");
    }
}

#[tokio::test]
async fn gemini_prefix_keeps_fixed_instructions_stable_across_direct_and_routed_rotations() {
    use deskdive::models::routing::{RoutingConfig, build_models};
    for (routed, enabled) in [(false, true), (true, true), (true, false)] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let routes = RoutingConfig::from_toml_str(&format!(
            r#"
            [routing]
            speech = "passthrough"
            brain = "live"
            motor = "direct"
            verify = "os"
            [profiles.live]
            adapter = "gemini-live"
            endpoint = "ws://{}"
            api_key_env = "CARGO_PKG_NAME"
            cache = {{ gemini_prefix = {enabled}, prompt_cache_key = "other-provider" }}
        "#,
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let brain = if routed {
            build_models(&routes).unwrap().brain
        } else {
            brain::build_with_vision(
                &routes.profiles["live"],
                Some("fixture"),
                brain::MotorMode::Direct,
                brain::Vision::default(),
            )
            .unwrap()
        };
        let mut ctx = live_context("prefix");
        ctx.execution_mode = deskdive::control::ExecutionMode::Guide;
        let (input, rx) = unbounded();
        let mut events = brain.open(ctx, rx.boxed());
        let ((mut old, first), event) = tokio::join!(live_setup(&listener), events.next());
        assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
        send(&mut old, json!({"serverContent":{"inputTranscription":{"text":"first question"},"turnComplete":true},"usageMetadata":{"promptTokenCount":96000}})).await;
        assert_eq!(events.next().await.unwrap().unwrap(), BrainEvent::Finished);
        let BrainEvent::BarrierReady(rotation) = events.next().await.unwrap().unwrap() else {
            panic!()
        };
        input
            .unbounded_send(BrainInput::RotateEpoch(rotation))
            .unwrap();
        let ((_new, second), event) = tokio::join!(live_setup(&listener), events.next());
        assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
        let parts = second["systemInstruction"]["parts"].as_array().unwrap();
        assert!(!second.to_string().contains("other-provider"));
        assert!(
            parts.last().unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("first question")
        );
        if enabled {
            assert_eq!(parts[0], first["systemInstruction"]["parts"][0]);
        } else {
            assert_eq!(parts.len(), 1);
        }
    }
}

#[tokio::test]
async fn routed_gemini_text_uploads_first_screenshot_without_pcm() {
    let (listener, _io, handle) = routed_live().await;
    handle.command("Describe the screen".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert_eq!(
        receive(&mut ws).await["realtimeInput"]["text"],
        "Describe the screen"
    );
    assert_eq!(
        receive(&mut ws).await["realtimeInput"]["video"]["mimeType"],
        "image/jpeg"
    );
    handle.stop().await.unwrap();
}

fn f8(pressed: bool) -> InputKind {
    InputKind::Key {
        key: "F8".into(),
        pressed,
    }
}

async fn pointing_session(
    mode: ExecutionMode,
) -> (
    Arc<support::Harness>,
    ControlHandle,
    Socket,
    Observation,
    Value,
) {
    let (io, owner, ws, source, clean, _) = pointing_session_with_receipts(mode, false).await;
    (io, owner, ws, source, clean)
}

async fn pointing_session_with_receipts(
    mode: ExecutionMode,
    companion: bool,
) -> (
    Arc<support::Harness>,
    ControlHandle,
    Socket,
    Observation,
    Value,
    UnboundedReceiver<BrainEvent>,
) {
    let (listener, brain) = adapter().await;
    let (brain, receipts) = observe_brain(brain);
    let io = Arc::new(support::Harness::default());
    let mut source = io.observe(Default::default()).await.unwrap();
    source.pointer = Some(PointerState {
        point: NormPoint { x: 0.25, y: 0.5 },
        left: false,
        right: false,
        scroll: 0,
    });
    if companion {
        source.monitors.push(deskdive::desktop::MonitorInfo {
            id: "primary".into(),
            bounds: source.bounds,
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        });
    }
    io.observations.lock().unwrap().push_back(source.clone());
    let mut config = support::config();
    config.conversational_pointing = true;
    config.interrupt_on_external_input = true;
    config.execution_mode = mode;
    config.companion.enabled = companion;
    config.companion.allow_pointer_hint = companion;
    let owner = start_control(
        config,
        io.clone(),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain,
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: ModelCapabilities {
                brain_video: true,
                brain_audio_input: true,
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    owner.command("Describe this window".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["text"].is_string());
    let clean = receive(&mut ws).await;
    assert_eq!(clean["realtimeInput"]["video"]["mimeType"], "image/jpeg");
    // The owner must have consumed the initial upload receipt before F8.
    let mut events = owner.events().await.unwrap();
    send(
        &mut ws,
        json!({"serverContent":{"outputTranscription":{"text":"ready"}}}),
    )
    .await;
    assert!(
        matches!(timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Text(text) if text == "ready")
    );
    (io, owner, ws, source, clean, receipts)
}

async fn wait_for_stalled_canvas(io: &support::Harness) {
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"canvas") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_stalled_pointing_canvas_cannot_block_physical_escape() {
    let (io, owner, _ws, _, _) = pointing_session(ExecutionMode::Standard).await;
    io.stall_canvas
        .store(true, std::sync::atomic::Ordering::Relaxed);
    io.physical(f8(true));
    wait_for_stalled_canvas(&io).await;
    io.physical(InputKind::Key {
        key: "Escape".into(),
        pressed: true,
    });
    let status = timeout(Duration::from_millis(100), owner.status())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, SessionState::Paused);
    assert_eq!(status.pause_cause, Some(PauseCause::PhysicalTakeover));
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn pointer_hint_is_replaced_by_physical_f8_and_only_the_clear_restores_clean_evidence() {
    use deskdive::host::{
        CompanionSignal, ExternalHost, ExternalReply, ExternalRequest, PointerHint,
    };

    let (io, owner, mut ws, source, clean, mut events) =
        pointing_session_with_receipts(ExecutionMode::Standard, true).await;
    assert!(matches!(
        observed_event(&mut events).await,
        BrainEvent::EpochStarted { .. }
    ));
    let initial = frame_receipt(&mut events, FrameView::Clean).await;
    let FrameRecipient::Inference(exchange) = initial.recipient else {
        unreachable!()
    };
    assert_eq!(
        observed_event(&mut events).await,
        BrainEvent::TextDelta("ready".into())
    );
    let mut before = owner.status().await.unwrap();
    let captures = io.captures.load(std::sync::atomic::Ordering::Relaxed);
    let original = source.frame.as_raw().clone();
    let ExternalReply::Registered(caps) = owner
        .request(ExternalRequest::RegisterClient)
        .await
        .unwrap()
    else {
        panic!("expected companion registration");
    };
    let hint = PointerHint {
        source: initial.source,
        display_id: "primary".into(),
        bounds: source.bounds,
        topology_revision: 1,
        point: NormPoint { x: 0.75, y: 0.25 },
        ttl_ms: 1000,
    };
    let request = |sequence, hint| ExternalRequest::Companion {
        client: caps.client_scope,
        sequence,
        signal: CompanionSignal::PointerHint(hint),
    };
    assert!(matches!(
        owner.request(request(1, hint.clone())).await.unwrap(),
        ExternalReply::Acknowledged
    ));
    before.supervision.as_mut().unwrap().companion_connected = true;
    let marked = receive(&mut ws).await;
    assert_ne!(marked, clean);
    let decorated = frame_receipt(&mut events, FrameView::Decorated).await;
    assert_eq!(decorated.source, initial.source);
    assert_eq!(decorated.recipient, initial.recipient);
    assert!(
        decorated
            .inference_ack(exchange, decorated.frame, Some(initial))
            .is_none()
    );
    assert_eq!(*io.pointer_hint.lock().unwrap(), Some(hint.clone()));
    io.input.push(InputEvent {
        source: InputSource::Synthetic,
        at: Instant::now(),
        server_time_ms: None,
        kind: f8(true),
    });
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    assert_eq!(*io.pointer_hint.lock().unwrap(), Some(hint.clone()));
    io.physical(f8(true));
    let physical = receive(&mut ws).await;
    assert_ne!(physical, marked);
    assert_ne!(physical, clean);
    let physical_receipt = frame_receipt(&mut events, FrameView::Decorated).await;
    assert_eq!(physical_receipt.source, initial.source);
    assert_eq!(physical_receipt.recipient, initial.recipient);
    assert!(physical_receipt.frame.sequence > decorated.frame.sequence);
    assert!(io.pointer_hint.lock().unwrap().is_none());
    assert_eq!(
        *io.pointing_cue.lock().unwrap(),
        source.pointer.map(|p| p.point)
    );
    io.physical(f8(true));
    assert!(owner.request(request(2, hint)).await.is_err());
    assert!(timeout(Duration::from_millis(80), ws.next()).await.is_err());
    io.physical(f8(false));
    assert_eq!(receive(&mut ws).await, clean);
    let clear = frame_receipt(&mut events, FrameView::CleanPostPointing).await;
    assert_eq!(clear.source, initial.source);
    assert_eq!(clear.recipient, initial.recipient);
    assert!(clear.frame.sequence > physical_receipt.frame.sequence);
    assert!(clear.acknowledged_baseline.is_none());
    assert_eq!(
        clear.inference_ack(exchange, clear.frame, Some(initial)),
        Some(deskdive::frame::FrameDelivery::Sent(
            initial.source.observation_id.get()
        ))
    );
    assert!(io.pointer_hint.lock().unwrap().is_none());
    assert_eq!(*io.pointing_cue.lock().unwrap(), None);
    assert_eq!(owner.status().await.unwrap(), before);
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(
        io.captures.load(std::sync::atomic::Ordering::Relaxed),
        captures
    );
    assert_eq!(source.frame.as_raw(), &original);
    assert!(
        timeout(Duration::from_millis(100), ws.next())
            .await
            .is_err()
    );
    assert!(events.try_recv().is_err());
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn physical_f8_delivers_short_and_moving_holds_without_recapturing_or_idle_work() {
    use std::sync::atomic::Ordering;
    let (io, owner, mut ws, source, clean) = pointing_session(ExecutionMode::Standard).await;
    let before = owner.status().await.unwrap();
    let original = source.frame.as_raw().clone();
    let captures = io.captures.load(Ordering::Relaxed);
    let check_mark = |frame: Value, x| {
        let data = frame["realtimeInput"]["video"]["data"].as_str().unwrap();
        let image = image::load_from_memory(&STANDARD.decode(data).unwrap())
            .unwrap()
            .to_rgb8();
        assert_eq!(image.dimensions(), source.frame.dimensions());
        assert!(image.get_pixel(x, 24)[0] > 120);
    };
    io.input.push(InputEvent {
        source: InputSource::Synthetic,
        at: Instant::now(),
        server_time_ms: None,
        kind: f8(true),
    });
    assert_eq!(owner.status().await.unwrap(), before);
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    io.physical(f8(true));
    io.physical(f8(false));
    check_mark(receive(&mut ws).await, 16);
    assert_eq!(receive(&mut ws).await, clean);

    io.physical(f8(true));
    check_mark(receive(&mut ws).await, 16);
    io.physical(f8(true));
    // The source spans 640 desktop pixels, with a 64-pixel raster.
    io.physical(InputKind::Motion { dx: 319.5, dy: 0. });
    check_mark(receive(&mut ws).await, 47);
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert_eq!(
        *io.pointing_cue.lock().unwrap(),
        Some(NormPoint { x: 0.75, y: 0.5 })
    );
    io.physical(f8(false));
    assert_eq!(receive(&mut ws).await, clean);
    assert_eq!(owner.status().await.unwrap(), before);
    assert_eq!(source.frame.as_raw(), &original);
    assert_eq!(*io.pointing_cue.lock().unwrap(), None);
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());

    let paints = io.scenes.lock().unwrap().len();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(4)).await;
    tokio::time::resume();
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());
    assert_eq!(io.captures.load(Ordering::Relaxed), captures);
    assert_eq!(io.scenes.lock().unwrap().len(), paints);
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn finishing_a_turn_bounds_a_stalled_pointing_clear() {
    use std::sync::atomic::Ordering;
    let (io, owner, mut ws, _, clean) = pointing_session(ExecutionMode::Standard).await;
    io.physical(f8(true));
    assert_ne!(receive(&mut ws).await, clean);
    io.stall_canvas.store(true, Ordering::Relaxed);
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    wait_for_stalled_canvas(&io).await;
    io.stall_canvas.store(false, Ordering::Relaxed);
    timeout(Duration::from_millis(100), owner.status())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receive(&mut ws).await, clean);
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn finishing_a_turn_clears_the_held_pointer_on_the_retained_socket() {
    let (io, owner, mut ws, _, clean) = pointing_session(ExecutionMode::Standard).await;
    io.physical(f8(true));
    assert_ne!(receive(&mut ws).await, clean);
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    assert_eq!(receive(&mut ws).await, clean);
    io.physical(InputKind::Motion { dx: 40., dy: 0. });
    io.physical(f8(false));
    assert_eq!(owner.status().await.unwrap().state, SessionState::Ready);
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn review_retires_the_hold_and_f8_cannot_change_the_pin_or_approve() {
    let (io, owner, mut ws, source, clean) = pointing_session(ExecutionMode::StepConfirm).await;
    let original = source.frame.as_raw().clone();
    io.physical(f8(true));
    assert_ne!(receive(&mut ws).await, clean);
    let mut events = owner.events().await.unwrap();
    send(
        &mut ws,
        json!({"toolCall":{"functionCalls":[
            {"id":"review","name":"key","args":{"chord":["Delete"]}}
        ]}}),
    )
    .await;
    assert_eq!(receive(&mut ws).await, clean);
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap(),
        SessionEvent::State(SessionState::Reviewing)
    ));
    let review = io.last_review();
    let status = owner.status().await.unwrap();
    io.physical(f8(false));
    io.physical(f8(true));
    io.physical(InputKind::Motion { dx: 40., dy: 0. });
    io.physical(f8(false));
    assert_eq!(owner.status().await.unwrap(), status);
    assert_eq!(io.last_review(), review);
    assert_eq!(source.frame.as_raw(), &original);
    assert_eq!(*io.pointing_cue.lock().unwrap(), None);
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn f8_during_actuation_cancels_the_job_revokes_authority_and_releases_inputs() {
    let (io, owner, mut ws, _, clean) = pointing_session(ExecutionMode::Standard).await;
    let before = owner.status().await.unwrap();
    io.physical(f8(true));
    assert_ne!(receive(&mut ws).await, clean);
    block_action(&io, &mut ws).await;
    assert_eq!(receive(&mut ws).await, clean);
    io.physical(f8(false));
    let bound = io.capabilities().intervention.unwrap().relinquishment_bound;
    io.physical(f8(true));
    let after = timeout(bound, owner.status()).await.unwrap().unwrap();
    assert_eq!(after.state, SessionState::Paused);
    assert_eq!(after.pause_cause, Some(PauseCause::PhysicalTakeover));
    assert_ne!(after.execution_epoch, before.execution_epoch);
    assert!(after.grant_owner.is_none());
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.actuator.try_lock().is_ok());
    assert!(io.applied.lock().unwrap().is_empty());
    let trace = io.trace.lock().unwrap().clone();
    assert!(
        trace.iter().rposition(|&s| s == "release").unwrap()
            > trace.iter().position(|&s| s == "holding").unwrap()
    );
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn external_f8_can_only_interrupt_and_escape_still_stops_a_hold() {
    for external in [true, false] {
        let (io, owner, mut ws, _, clean) = pointing_session(ExecutionMode::Standard).await;
        io.physical(f8(true));
        assert_ne!(receive(&mut ws).await, clean);
        let escape = InputKind::Key {
            key: "Escape".into(),
            pressed: true,
        };
        if external {
            io.input.push(InputEvent {
                source: InputSource::ExternalInjected,
                at: Instant::now(),
                server_time_ms: None,
                kind: f8(true),
            });
        } else {
            io.physical(escape.clone());
        }
        let status = owner.status().await.unwrap();
        assert_eq!(status.state, SessionState::Paused);
        assert_eq!(
            status.pause_cause,
            Some(if external {
                PauseCause::ExternalInput
            } else {
                PauseCause::PhysicalTakeover
            })
        );
        io.physical(InputKind::Motion { dx: 24., dy: 0. });
        io.physical(f8(false));
        assert_eq!(owner.status().await.unwrap(), status);
        if external {
            owner.stop().await.unwrap();
        } else {
            io.physical(InputKind::Key {
                key: "Escape".into(),
                pressed: false,
            });
            io.physical(escape);
            assert_eq!(
                owner.status().await.unwrap().state,
                SessionState::Terminated
            );
        }
    }
}

async fn wait_listening(handle: &ControlHandle) {
    timeout(Duration::from_secs(3), async {
        loop {
            let state = handle.status().await.unwrap().state;
            if state == SessionState::Listening {
                return;
            }
            assert_eq!(state, SessionState::Running);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unexpected_dormant_tool_call_retires_the_socket_without_acting_or_pausing() {
    let (listener, io, handle) = routed_live().await;
    handle.command("Describe the display".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["text"].is_string());
    assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
    send(&mut ws, json!({"serverContent":{"turnComplete":true}})).await;
    wait_listening(&handle).await;
    let mut events = handle.events().await.unwrap();
    send(&mut ws, json!({"toolCall":{"functionCalls":[{"id":"stray","name":"text","args":{"text":"unprompted"}}]}})).await;
    let closed = timeout(Duration::from_secs(3), ws.next()).await.unwrap();
    assert!(!matches!(closed, Some(Ok(message)) if !message.is_close()));
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(events.try_recv().is_err());

    handle.command("Describe it again".into()).await.unwrap();
    let (mut fresh, _) = handshake(&listener).await;
    assert_eq!(
        receive(&mut fresh).await["realtimeInput"]["text"],
        "Describe it again"
    );
    handle.stop().await.unwrap();
}

#[tokio::test]
async fn dormant_terminal_events_keep_the_next_tool_withdrawal_on_the_right_turn() {
    for interrupted in [false, true] {
        let (listener, io, handle) = routed_live().await;
        handle.command("describe this screen".into()).await.unwrap();
        let (mut old, _) = handshake(&listener).await;
        assert!(receive(&mut old).await["realtimeInput"]["text"].is_string());
        assert!(receive(&mut old).await["realtimeInput"]["video"].is_object());
        send(&mut old, json!({"serverContent":{"turnComplete":true}})).await;
        wait_listening(&handle).await;

        // The rotation barrier proves the owner saw the dormant terminal event
        // before accepting a new command on the retained stream.
        send(
            &mut old,
            json!({
                "serverContent":{"interrupted":interrupted,"turnComplete":true},
                "usageMetadata":{"promptTokenCount":96000}
            }),
        )
        .await;
        let (mut next, _) = handshake(&listener).await;
        assert!(
            timeout(Duration::from_secs(3), old.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_close()
        );
        handle.command("continue the task".into()).await.unwrap();
        assert!(receive(&mut next).await["realtimeInput"]["text"].is_string());
        assert!(receive(&mut next).await["realtimeInput"]["video"].is_object());
        block_action(&io, &mut next).await;
        let token = io.tokens.lock().unwrap()[0].clone();
        send(&mut next, json!({"toolCallCancellation":{"ids":["job"]}})).await;
        timeout(Duration::from_secs(2), token.cancelled())
            .await
            .expect("active call was not withdrawn");
        assert!(io.applied.lock().unwrap().is_empty());
        handle.stop().await.unwrap();
    }
}

#[tokio::test]
async fn idle_rotation_keeps_setup_for_usage_only_and_retries_after_new_work() {
    for passive in [true, false] {
        let (listener, _io, handle) = routed_live().await;
        handle.command("Describe this screen".into()).await.unwrap();
        let (mut old, _) = handshake(&listener).await;
        assert!(receive(&mut old).await["realtimeInput"]["text"].is_string());
        assert!(receive(&mut old).await["realtimeInput"]["video"].is_object());
        send(&mut old, json!({"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":96000}})).await;
        wait_listening(&handle).await;

        let (stream, _) = timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut replacement = accept_async(stream).await.unwrap();
        assert!(receive(&mut replacement).await["setup"].is_object());
        if passive {
            send(&mut old, json!({"usageMetadata":{"promptTokenCount":1}})).await;
            // Receipt of the ping proves the old socket consumed the usage packet before setupComplete.
            old.send(Message::Ping(vec![1].into())).await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(3), old.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                Message::Pong(vec![1].into())
            );
            send(&mut replacement, json!({"setupComplete":{}})).await;
        } else {
            // A real Owner-admitted command revokes the in-flight setup. The
            // provider's transcript is not a second committed user prompt.
            handle.command("extra turn".into()).await.unwrap();
            assert_eq!(
                receive(&mut old).await["realtimeInput"]["text"],
                "extra turn"
            );
            assert!(receive(&mut old).await["realtimeInput"]["video"].is_object());
            send(&mut old, json!({"serverContent":{"inputTranscription":{"text":"background speech"},"outputTranscription":{"text":"late answer"},"turnComplete":true}})).await;
            wait_listening(&handle).await;
            let (retry, setup) = live_setup(&listener).await;
            let prefix = setup["systemInstruction"].to_string();
            assert_eq!(prefix.matches("extra turn").count(), 1, "{prefix}");
            assert_eq!(prefix.matches("late answer").count(), 1, "{prefix}");
            assert!(!prefix.contains("background speech"), "{prefix}");
            replacement = retry;
        }
        assert!(
            timeout(Duration::from_secs(3), old.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_close()
        );
        handle.command("Continue".into()).await.unwrap();
        assert_eq!(
            receive(&mut replacement).await["realtimeInput"]["text"],
            "Continue"
        );
        handle.stop().await.unwrap();
    }
}

#[tokio::test]
async fn ordinary_utterances_share_one_socket_then_rotate_while_listening() {
    let (listener, io, handle) = routed_live().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![2048; 4800]).unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["audio"].is_object());
    assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
    let first = handle.status().await.unwrap();
    send(&mut ws, json!({"serverContent":{"inputTranscription":{"text":"first question"},"outputTranscription":{"text":"first answer"},"turnComplete":true}})).await;
    wait_listening(&handle).await;
    assert!(handle.status().await.unwrap().generation_id > first.generation_id);
    mic.unbounded_send(vec![0; 4800]).unwrap();
    assert!(
        timeout(Duration::from_millis(100), ws.next())
            .await
            .is_err()
    );
    mic.unbounded_send(vec![3000; 4800]).unwrap();
    let onset = receive(&mut ws).await;
    let data = STANDARD
        .decode(onset["realtimeInput"]["audio"]["data"].as_str().unwrap())
        .unwrap();
    assert!(data.ends_with(&3000_i16.to_le_bytes().repeat(4800)));
    assert_eq!(handle.status().await.unwrap().state, SessionState::Running);
    send(&mut ws, json!({"serverContent":{"inputTranscription":{"text":"second question"},"outputTranscription":{"text":"second answer"},"turnComplete":true},"usageMetadata":{"promptTokenCount":96000}})).await;
    wait_listening(&handle).await;
    let (mut next, setup) = live_setup(&listener).await;
    let instructions = setup["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap();
    for line in [
        "first question",
        "first answer",
        "second question",
        "second answer",
    ] {
        assert_eq!(instructions.matches(line).count(), 1, "{instructions}");
    }
    assert!(
        timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_close()
    );
    handle.command("Describe my display".into()).await.unwrap();
    assert_eq!(
        receive(&mut next).await["realtimeInput"]["text"],
        "Describe my display"
    );
    assert!(receive(&mut next).await["realtimeInput"]["video"].is_object());
    send(
        &mut next,
        json!({"toolCall":{"functionCalls":[{"id":"inspect","name":"inspect","args":{}}]}}),
    )
    .await;
    let answer = receive(&mut next).await;
    assert_eq!(
        answer["toolResponse"]["functionResponses"][0]["response"]["result"]["status"], "executed",
        "{answer}"
    );
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    handle.stop().await.unwrap();
}

#[tokio::test]
async fn initial_memory_snapshot_is_not_read_again_on_reopen() {
    // Run with a private HOME without changing any parallel test's environment.
    const CHILD: &str = "DESKDIVE_TEST_REALTIME_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "initial_memory_snapshot_is_not_read_again_on_reopen",
                "--test-threads=1",
                "-q",
            ])
            .env(CHILD, dir.path())
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let root = std::path::PathBuf::from(home).join(".config/deskdive");
    let store = deskdive::config::MemoryStore::new(&root, &Default::default()).unwrap();
    store
        .replace(store.load().unwrap().revision, "pinned preference")
        .unwrap();
    let (listener, brain) = adapter().await;
    for generation in 1..=3 {
        // Keep fixture I/O and previous connections outside this generation's deadline.
        let mut ctx = live_context("cached");
        ctx.memory.enabled = true;
        ctx.generation_id = generation;
        if generation == 3 {
            ctx.execution_mode = deskdive::control::ExecutionMode::Guide;
        }
        let mut events = brain.open(ctx, futures::stream::pending().boxed());
        let ((mut ws, setup), event) = tokio::join!(live_setup(&listener), events.next());
        assert!(matches!(event, Some(Ok(BrainEvent::EpochStarted { .. }))));
        assert!(
            setup["systemInstruction"]
                .to_string()
                .contains("pinned preference")
        );
        ws.close(None).await.unwrap();
        assert!(events.next().await.is_none());
        if generation == 1 {
            std::fs::rename(root.join("memory"), root.join("offline")).unwrap();
        }
    }
    // Even loading a missing file would have recreated the lock directory.
    assert!(!root.join("memory").exists());
}

#[tokio::test]
async fn dormant_socket_has_no_turn_timeout_and_graceful_close_allows_next_command() {
    let (listener, _io, handle) = routed_live().await;
    handle.command("Describe the display".into()).await.unwrap();
    let (mut ws, _) = handshake(&listener).await;
    assert!(receive(&mut ws).await["realtimeInput"]["text"].is_string());
    assert!(receive(&mut ws).await["realtimeInput"]["video"].is_object());
    send(&mut ws, json!({"serverContent":{"outputTranscription":{"text":"The editor is open"},"turnComplete":true}})).await;
    wait_listening(&handle).await;
    let mut events = handle.events().await.unwrap();
    tokio::time::pause();
    tokio::time::advance(support::config().model_timeout + Duration::from_secs(1)).await;
    tokio::time::resume();
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Listening
    );
    ws.close(None).await.unwrap();
    timeout(Duration::from_secs(3), async {
        while let Some(Ok(message)) = ws.next().await {
            if message.is_close() {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(events.try_recv().is_err());
    handle
        .command("Start a new description".into())
        .await
        .unwrap();
    let (mut new, setup) = live_setup(&listener).await;
    let instructions = setup["systemInstruction"].to_string();
    assert!(
        instructions.contains("Describe the display"),
        "{instructions}"
    );
    assert!(
        instructions.contains("The editor is open"),
        "{instructions}"
    );
    assert_eq!(
        receive(&mut new).await["realtimeInput"]["text"],
        "Start a new description"
    );
    handle.stop().await.unwrap();
}
