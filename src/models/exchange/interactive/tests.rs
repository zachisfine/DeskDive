use super::*;
use crate::{
    audio::PlaybackPosition,
    config::{MemoryProfileId, MemoryRevision, MemorySnapshot},
    context::SessionContext,
    control::{Evidence, ExecutionEpoch, PointingCue, ProposalOrigin},
    host::ClientId,
    models::{
        CapabilityRole, ConnectionId, OutputId, PlaybackPrecision, ProfileConfig, Verdict,
        brain::qwen_omni_realtime::DashScopeRealtime, wire::realtime::OpenAiRealtime,
    },
    surface::SurfaceBindingRef,
};
use futures::{SinkExt, channel::mpsc};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

/// A Standard snapshot with a summary and reference memory.
pub(in crate::models) fn snapshot_with_memory() -> EpochSnapshot {
    EpochSnapshot {
        execution_mode: ExecutionMode::Standard,
        anchors: Default::default(),
        summary: "earlier turn".into(),
        memory: Some(MemorySnapshot {
            profile: MemoryProfileId::default(),
            revision: MemoryRevision(1),
            text: "remember this".into(),
        }),
    }
}

#[test]
fn base_instructions_come_first_and_speech_gets_none() {
    let prefix = snapshot_with_memory();
    for split in [false, true] {
        let parts = instruction_parts(&prefix, split, Some("BASE"));
        assert!(parts[0].starts_with("BASE\n"), "{split}");
        assert!(parts[0].contains("remember this"), "{split}");
        // A stable prefix keeps the growing summary out of the first part.
        assert_eq!(parts[0].contains("earlier turn"), !split);
        assert_eq!(parts.len(), if split { 2 } else { 1 });
    }
    assert!(instruction_parts(&prefix, false, None).is_empty());
    assert!(instruction_parts(&prefix, true, None).is_empty());
}

fn ctx() -> Ctx {
    Ctx {
        session_id: "test".into(),
        generation_id: 1,
        command_origin: None,
        deadline: Instant::now() + Duration::from_secs(10),
        execution_mode: ExecutionMode::Standard,
        budget: None,
        memory: Default::default(),
        cancellation_token: Default::default(),
    }
}

fn snapshot() -> ExchangeSnapshot {
    let origin = ProposalOrigin {
        session_id: "test".into(),
        epoch: ExecutionEpoch(2),
        generation_id: 3,
        turn_id: 4,
    };
    ExchangeSnapshot {
        response: ResponseBinding {
            exchange: ExchangeRef {
                connection_id: ConnectionId(1),
                prompt_epoch: EpochId(1),
                stream_turn: 1,
                exchange_id: 8,
            },
            origin: origin.clone(),
        },
        surface: SurfaceBindingRef {
            surface_id: 2,
            binding_generation: 1,
        },
        handover: Arc::new(
            SessionContext::default().handover(CapabilityRole::Brain, ExecutionMode::Standard),
        ),
        deadline: Some(ctx().deadline),
        playback: None,
        playback_precision: PlaybackPrecision::Unknown,
        tool: Some((
            "c".into(),
            StepRef {
                origin,
                proposal_id: 6,
                step_index: 0,
            },
        )),
    }
}

fn observation(observation_id: u64, shade: u8) -> Observation {
    Observation {
        observation_id,
        captured_at: Instant::now(),
        bounds: Rect {
            x: 0,
            y: 0,
            width: 32,
            height: 32,
        },
        frame: Arc::new(image::RgbaImage::from_pixel(
            32,
            32,
            image::Rgba([shade, shade, shade, 255]),
        )),
        monitors: Vec::new(),
        active_window: None,
        pointer: None,
    }
}

#[test]
fn negotiated_capabilities_limit_declarations_and_reject_required_tools() {
    let session = negotiate(
        &json!({"id":"peer","capabilities":{
            "tools":false,"vision":true,"max_fps":5,"max_image_size":[640,480],
            "usage":"cumulative","resume":true,"no_store":true
        }}),
        InteractiveCapabilities {
            vision: true,
            tools: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(session.engine_session.as_deref(), Some("peer"));
    let caps = session.capabilities;
    assert!(caps.vision && !caps.audio_input && !caps.tools && caps.resume && caps.no_store);
    assert_eq!(caps.max_image_size, Some((640, 480)));
    assert_eq!(caps.max_fps, Some(5));
    assert_eq!(caps.usage, UsageScope::Cumulative);
    assert!(
        caps.validate(false, false, PlaybackPrecision::Unknown)
            .is_ok()
    );
    assert!(matches!(
        caps.validate(true, false, PlaybackPrecision::Confirmed),
        Err(ModelError::Config(_))
    ));
    assert!(!caps.image_ready(true, true));
}

#[tokio::test]
async fn route_binding_checks_tool_and_playback_requirements_after_setup() {
    for (tools, strict, allowed) in [
        (Some(false), false, true),
        (None, false, true),
        (Some(true), false, false),
        (None, true, false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut live = client(&listener, "openai-realtime");
        live.tools = tools;
        live.strict_confirmed_playback = strict;
        let prefix = snapshot().handover;
        let (result, ()) = tokio::join!(live.connect(true, &prefix.snapshot, false), async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            write(&mut ws,json!({"type":"session.created","session":{"id":"s","capabilities":{"tools":false}}})).await;
            let update = read(&mut ws).await;
            assert!(update["session"].get("tools").is_none());
            write(&mut ws, json!({"type":"session.updated","session":{}})).await;
        });
        if allowed {
            assert!(!result.unwrap().capabilities.tools);
        } else {
            assert!(matches!(result, Err(ModelError::Config(_))));
        }
    }
}

#[test]
fn coalescing_only_slows_the_recipient_that_dropped_a_frame() {
    let mut sessions = [8, 8].map(|fps| Session {
        capabilities: InteractiveCapabilities {
            vision: true,
            ..Default::default()
        },
        pacer: FramePacer::new(fps),
        ..Default::default()
    });
    let now = Instant::now();
    for session in &mut sessions {
        session.pacer.request(CapturePriority::Inference);
        FramePacer::next_recipient([((), &mut session.pacer)], now).unwrap();
        session.queue_frame(observation(1, 0), 7);
    }
    sessions[0].queue_frame(observation(2, 40), 7);
    assert_eq!(
        sessions[0].pacer.due_at(now),
        Some(now + Duration::from_millis(250))
    );
    assert_eq!(
        sessions[1].pacer.due_at(now),
        Some(now + Duration::from_millis(125))
    );
}

#[tokio::test]
async fn retirement_notifies_owner_before_a_stalled_cancel_write() {
    let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let called = stalled.clone();
    let (resume, blocked) = tokio::sync::oneshot::channel();
    let mut events = output(ctx(), move |events| async move {
        let mut session = Session {
            active: Some(snapshot().response),
            answer: "draft".into(),
            ..Default::default()
        };
        session.folded.append("settled action".into());
        session
            .interrupt(&events, async {
                called.store(true, std::sync::atomic::Ordering::SeqCst);
                blocked.await.unwrap();
                Ok(())
            })
            .await?;
        assert!(session.active.is_none() && session.answer.is_empty());
        assert_eq!(session.folded.summary(), "settled action");
        Ok(())
    });
    assert_eq!(
        events.next().await.unwrap().unwrap(),
        BrainEvent::Interrupted
    );
    assert!(!stalled.load(std::sync::atomic::Ordering::SeqCst));
    assert!(events.next().now_or_never().is_none());
    assert!(stalled.load(std::sync::atomic::Ordering::SeqCst));
    resume.send(()).unwrap();
    assert!(events.next().await.is_none());
}

#[test]
fn execution_receipt_is_not_post_action_evidence() {
    let after = Instant::now();
    let target = PostAction::After {
        before: Some(1),
        completed: Some(after),
    };
    assert!(!target.accepts(&observation(1, 0)));
    let mut frame = observation(2, 0);
    frame.captured_at = after - Duration::from_millis(1);
    assert!(!target.accepts(&frame));
    frame.captured_at = after;
    assert!(target.accepts(&frame));
    let mut result = json!({"status":"executed"});
    Session::delivery_failure(&mut result, RefusalCode::FrameDeliveryUnavailable);
    assert_eq!(
        result,
        json!({"status":"executed","frame_delivery":"frame_delivery_unavailable","retryable":false})
    );
}

#[tokio::test(start_paused = true)]
async fn tap_and_marks_cannot_resume_a_turn_and_the_turn_deadline_wins() {
    let state = snapshot();
    let mut wait = VisualWait {
        command_id: "c".into(),
        target: PostAction::Verified(2),
        deadline: Instant::now() + Duration::from_millis(90),
        step: state.tool.map(|(_, s)| s),
        pending: None,
        offered: None,
        answer: None,
    };
    let offered = FrameSequence {
        stream_generation: 1,
        sequence: 1,
    };
    let active = &state.response;
    wait.offer(&observation(2, 0), 7, active.exchange, 2, offered);
    let clean = FrameDelivery {
        recipient: FrameRecipient::Inference(active.exchange),
        frame: offered,
        source: wait.pending.as_ref().unwrap().expected,
        view: FrameView::Clean,
        acknowledged_baseline: None,
    };
    let ready = |ack| wait.ready(Some(active), 7, ack, None);
    assert_eq!(
        ready(FrameDelivery {
            recipient: FrameRecipient::FrameTap(ClientId(uuid::Uuid::nil())),
            ..clean
        }),
        Ok(false)
    );
    assert_eq!(
        ready(FrameDelivery {
            view: FrameView::Decorated,
            ..clean
        }),
        Ok(false)
    );
    assert_eq!(ready(clean), Ok(true));
    tokio::time::advance(Duration::from_millis(90)).await;
    assert_eq!(ready(clean), Err(RefusalCode::FrameDeliveryTimeout));
}

#[test]
fn socket_reuse_requires_both_exact_origin_and_exchange() {
    let initial = snapshot();
    let (tx, owner) = ExchangeContext::open(initial.clone(), || None, ExchangeContext::current);
    let mut session = Session {
        owner,
        active: Some(initial.response.clone()),
        surface: Some(initial.surface),
        epoch: Some(PromptEpoch {
            connection_id: ConnectionId(1),
            prompt_epoch: EpochId(1),
        }),
        ..Default::default()
    };
    assert!(session.eligible());
    for change in 0..4 {
        let mut next = initial.clone();
        match change {
            0 => next.response.origin.epoch.0 += 1,
            1 => next.response.origin.generation_id += 1,
            2 => next.response.exchange.exchange_id += 1,
            _ => next.response.exchange.stream_turn += 1,
        }
        tx.send_replace(next);
        session.bind_response();
        assert!(session.stale_response(Some("old")));
        assert!(!session.eligible());
    }
    drop(tx);
    assert!(!session.eligible());
}

#[test]
fn playback_can_drain_after_terminal_without_rebinding_tool_authority() {
    let key = PlaybackKey {
        epoch: EpochId(1),
        output_id: OutputId(3),
    };
    let mut state = snapshot();
    state.playback = Some(key);
    let draining = Some(state.response.clone());
    let (tx, owner) = ExchangeContext::open(
        state,
        move || {
            Some(PlaybackPosition {
                key,
                samples: 240,
                precision: PlaybackPrecision::Confirmed,
            })
        },
        ExchangeContext::current,
    );
    let mut session = Session {
        owner,
        playback: Playback {
            draining,
            ..Default::default()
        },
        capabilities: InteractiveCapabilities {
            audio_output: true,
            truncate: true,
            ..Default::default()
        },
        ..Default::default()
    };
    session.playback.audio(Some(("item".into(), 0)), 960);
    assert!(matches!(
        session.playback_report(true),
        Some(Outbound::Truncate {
            audio_end_ms: 10,
            ..
        })
    ));
    assert!(!session.eligible());
    tx.send_modify(|s| s.response.exchange.stream_turn += 1);
    assert!(session.playback_report(true).is_none());
}

#[test]
fn playback_needs_the_real_key_and_position_and_respects_strict_precision() {
    let key = PlaybackKey {
        epoch: EpochId(1),
        output_id: OutputId(2),
    };
    let mut caps = InteractiveCapabilities {
        audio_output: true,
        truncate: true,
        ..Default::default()
    };
    for precision in [
        PlaybackPrecision::Unknown,
        PlaybackPrecision::Estimated,
        PlaybackPrecision::Confirmed,
    ] {
        let (tx, owner) = ExchangeContext::open(
            snapshot(),
            move || {
                Some(PlaybackPosition {
                    key,
                    samples: 245,
                    precision,
                })
            },
            ExchangeContext::current,
        );
        let owner = owner.unwrap();
        let mut playback = Playback::default();
        playback.audio(Some(("audio".into(), 1)), 4800);
        assert!(caps.validate(false, false, precision).is_ok());
        assert_eq!(
            caps.validate(false, true, precision).is_ok(),
            precision == PlaybackPrecision::Confirmed
        );
        assert!(playback.report(&owner, key, caps, false).is_none());
        let cutoff = playback.report(&owner, key, caps, true);
        assert_eq!(
            matches!(
                cutoff,
                Some(Outbound::Truncate {
                    audio_end_ms: 10,
                    ..
                })
            ),
            precision != PlaybackPrecision::Unknown
        );
        caps.cumulative_ack = true;
        playback.engine_turn = Some("turn".into());
        assert_eq!(
            matches!(
                playback.report(&owner, key, caps, false),
                Some(Outbound::Playback { samples: 245, .. })
            ),
            precision != PlaybackPrecision::Unknown
        );
        assert!(playback.report(&owner, key, caps, false).is_none());
        assert!(
            playback
                .report(
                    &owner,
                    PlaybackKey {
                        output_id: OutputId(3),
                        ..key
                    },
                    caps,
                    true
                )
                .is_none()
        );
        caps.cumulative_ack = false;
        drop(tx);
    }
}

const WAIT: Duration = Duration::from_secs(3);
type Peer = WebSocketStream<TcpStream>;

async fn read(ws: &mut Peer) -> Value {
    let packet = timeout(WAIT, ws.next()).await.unwrap().unwrap().unwrap();
    serde_json::from_slice(&packet.into_data()).unwrap()
}

async fn write(ws: &mut Peer, packet: Value) {
    ws.send(Message::text(packet.to_string())).await.unwrap();
}

struct Client {
    ws: Peer,
    input: mpsc::UnboundedSender<BrainInput>,
    events: mpsc::UnboundedReceiver<BrainEvent>,
    epoch: PromptEpoch,
}

fn client(listener: &TcpListener, dialect: &str) -> Live {
    let profile: ProfileConfig = serde_json::from_value(json!({
        "adapter": dialect,
        "endpoint": format!("ws://{}",listener.local_addr().unwrap()),
        "model":"live"
    }))
    .unwrap();
    match dialect {
        "gemini-live" => Live::new(&profile, None),
        "qwen-omni-realtime" => DashScopeRealtime::client(&profile, None, MotorMode::Direct),
        _ => OpenAiRealtime::client(&profile, None, MotorMode::Direct, false),
    }
    .unwrap()
}

impl Client {
    async fn open(dialect: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = client(&listener, dialect);
        let (input, rx) = mpsc::unbounded();
        let (state, mut stream) = ExchangeContext::open(
            snapshot(),
            || None,
            || Brain::open(&live, ctx(), rx.boxed()),
        );
        let (tx, mut events) = mpsc::unbounded();
        tokio::spawn(async move {
            while let Some(event) = stream.next().await {
                let event = event.unwrap();
                if let BrainEvent::EpochStarted {
                    connection_id,
                    prompt_epoch,
                } = event
                {
                    state.send_modify(|s| {
                        s.response.exchange.connection_id = connection_id;
                        s.response.exchange.prompt_epoch = prompt_epoch;
                    });
                }
                if tx.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
        let mut ws = accept_async(timeout(WAIT, listener.accept()).await.unwrap().unwrap().0)
            .await
            .unwrap();
        if dialect == "gemini-live" {
            assert!(read(&mut ws).await["setup"]["tools"].is_array());
            write(&mut ws, json!({"setupComplete":{}})).await;
        } else {
            write(&mut ws, json!({"type":"session.created"})).await;
            let setup = read(&mut ws).await;
            write(
                &mut ws,
                json!({"type":"session.updated","session":setup["session"]}),
            )
            .await;
        }
        let BrainEvent::EpochStarted {
            connection_id,
            prompt_epoch,
        } = timeout(WAIT, events.next()).await.unwrap().unwrap()
        else {
            panic!()
        };
        Self {
            ws,
            input,
            events,
            epoch: PromptEpoch {
                connection_id,
                prompt_epoch,
            },
        }
    }

    fn offer(&self, observation: Observation) {
        self.input
            .unbounded_send(BrainInput::Observation {
                observation,
                scene_revision: 7,
            })
            .unwrap();
    }

    async fn next(&mut self) -> BrainEvent {
        timeout(WAIT, self.events.next()).await.unwrap().unwrap()
    }

    async fn click(&mut self, gemini: bool) {
        let args = json!({"target":{"point":{"x":0.3,"y":0.4}}});
        let packet = if gemini {
            json!({"toolCall":{"functionCalls":[{"id":"c","name":"click","args":args}]}})
        } else {
            json!({"type":"response.done","response":{"id":"old","status":"completed","output":[
                {"type":"function_call","call_id":"c","name":"click","arguments":args.to_string()}]}})
        };
        write(&mut self.ws, packet).await;
        let BrainEvent::Update { envelope, .. } = self.next().await else {
            panic!()
        };
        assert_eq!(envelope.generation_id, 3);
        self.input
            .unbounded_send(BrainInput::ToolResult {
                command_id: "c".into(),
                result: ResultMsg::Verified(Evidence {
                    observation_id: 2,
                    verdict: Verdict::Confirmed {
                        reason: String::new(),
                    },
                    elapsed: Duration::ZERO,
                }),
            })
            .unwrap();
        if !gemini {
            assert_eq!(read(&mut self.ws).await["item"]["call_id"], "c");
        }
    }
}

#[tokio::test]
async fn delayed_repaint_keeps_microphone_live_and_precedes_each_trigger() {
    for dialect in ["gemini-live", "openai-realtime", "qwen-omni-realtime"] {
        let mut client = Client::open(dialect).await;
        let gemini = dialect == "gemini-live";
        client.click(gemini).await;
        client.offer(observation(1, 0));
        client
            .input
            .unbounded_send(BrainInput::Audio(vec![1, 2]))
            .unwrap();
        let audio = read(&mut client.ws).await;
        assert!(
            audio["realtimeInput"]["audio"].is_object()
                || audio["type"] == "input_audio_buffer.append"
        );
        assert!(
            timeout(Duration::from_millis(30), client.ws.next())
                .await
                .is_err()
        );
        client.offer(observation(2, 200));
        let frame = read(&mut client.ws).await;
        assert!(
            frame["realtimeInput"]["video"].is_object()
                || frame["item"]["content"][0]["type"] == "input_image"
                || frame["type"] == "input_image_buffer.append"
        );
        let trigger = read(&mut client.ws).await;
        assert!(if gemini {
            trigger["toolResponse"]["functionResponses"][0]["id"] == "c"
        } else {
            trigger["type"] == "response.create"
        });
        assert!(matches!(
            client.next().await,
            BrainEvent::FrameReceipt { delivery, .. } if delivery.view == FrameView::Clean && delivery.source.observation_id.get() == 2
        ));
    }
}

#[tokio::test]
async fn unchanged_clean_baseline_resumes_without_a_second_upload() {
    let mut client = Client::open("openai-realtime").await;
    client.offer(observation(1, 0));
    read(&mut client.ws).await;
    assert!(matches!(
        client.next().await,
        BrainEvent::FrameReceipt { delivery, .. } if delivery.view == FrameView::Clean && delivery.source.observation_id.get() == 1
    ));
    client.click(false).await;
    client.offer(observation(2, 0));
    assert_eq!(read(&mut client.ws).await["type"], "response.create");
    assert!(matches!(
        client.next().await,
        BrainEvent::FrameReceipt { delivery, .. } if delivery.acknowledged_baseline.is_some() && delivery.source.observation_id.get() == 2
    ));
}

#[tokio::test]
async fn timeout_preserves_execution_and_does_not_retry() {
    let mut client = Client::open("gemini-live").await;
    let start = Instant::now();
    client.click(true).await;
    let answer = read(&mut client.ws).await;
    assert!(start.elapsed() >= Duration::from_secs(1));
    let result = &answer["toolResponse"]["functionResponses"][0]["response"]["result"];
    assert_eq!(result["status"], "verified");
    assert_eq!(result["frame_delivery"], "frame_delivery_timeout");
    assert_eq!(result["retryable"], false);
}

#[tokio::test]
async fn barge_in_discards_the_pending_trigger_even_after_speech_stop() {
    let mut client = Client::open("openai-realtime").await;
    client.click(false).await;
    write(
        &mut client.ws,
        json!({"type":"input_audio_buffer.speech_started"}),
    )
    .await;
    assert_eq!(client.next().await, BrainEvent::Interrupted);
    write(
        &mut client.ws,
        json!({"type":"input_audio_buffer.speech_stopped"}),
    )
    .await;
    client.offer(observation(2, 255));
    assert!(
        timeout(Duration::from_millis(100), client.ws.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn physical_f8_replaces_hint_then_releases_to_the_clean_source() {
    let mut client = Client::open("openai-realtime").await;
    let source = observation(1, 32);
    client.offer(source.clone());
    let clean = read(&mut client.ws).await;
    assert!(matches!(
        client.next().await,
        BrainEvent::FrameReceipt { delivery, .. } if delivery.view == FrameView::Clean && delivery.source.observation_id.get() == 1
    ));
    let mut moved = source.clone();
    moved.bounds.x = -250;
    client
        .input
        .unbounded_send(BrainInput::Pointing {
            epoch: client.epoch,
            observation: moved,
            scene_revision: 7,
            cue: PointingCue {
                observation_id: 1,
                point: Some(NormPoint { x: 0.6, y: 0.4 }),
            },
        })
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), client.ws.next())
            .await
            .is_err()
    );
    let cue = |point| {
        client
            .input
            .unbounded_send(BrainInput::Pointing {
                epoch: client.epoch,
                observation: source.clone(),
                scene_revision: 7,
                cue: PointingCue {
                    observation_id: 1,
                    point,
                },
            })
            .unwrap()
    };
    cue(Some(NormPoint { x: 0.2, y: 0.3 }));
    let hint = read(&mut client.ws).await;
    cue(Some(NormPoint { x: 0.8, y: 0.9 }));
    let physical = read(&mut client.ws).await;
    assert_ne!(physical, hint);
    assert_ne!(physical, clean);
    cue(None);
    assert_eq!(read(&mut client.ws).await, clean);
    for view in [
        FrameView::Decorated,
        FrameView::Decorated,
        FrameView::CleanPostPointing,
    ] {
        assert!(
            matches!(client.next().await, BrainEvent::FrameReceipt {delivery,..} if delivery.view == view && delivery.source.observation_id.get() == 1)
        );
    }
    assert!(
        timeout(Duration::from_millis(50), client.events.next())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(50), client.ws.next())
            .await
            .is_err()
    );
}
