use std::time::Duration;

use super::*;
use crate::{
    control::{ExecutionEpoch, HeldGroup, HeldInputState, HeldKeys, HoldSpec, ProposalOrigin},
    desktop::{MouseButton, NormPoint},
    surface::frame::FrameFormat,
};
use serde_json::json;
use tokio::time::Instant;

use crate::{
    desktop::{DesktopBackend, Rect},
    subprocess::{Helper, HelperError},
    surface::frame::{FrameMetadata, FrameSequence},
};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

const BINDING: SurfaceBindingRef = SurfaceBindingRef {
    surface_id: 3,
    binding_generation: 4,
};
const OLD: SurfaceBindingRef = SurfaceBindingRef {
    binding_generation: 3,
    ..BINDING
};
const POINT: NormPoint = NormPoint { x: 0.25, y: 1.0 };

fn description() -> SurfaceCapabilities {
    SurfaceCapabilities {
        kind: SurfaceKind::ExternalControl,
        binding_generation: BINDING.binding_generation,
        gestures: GestureSet {
            r#move: true,
            click: true,
            drag: true,
            scroll: true,
            key: true,
            hold: true,
            text: true,
        },
        max_hold_ms: 500,
        frame_formats: vec![FrameFormat::Rgb3],
        regions: vec![],
    }
}

pub(super) fn settings() -> ExternalSurfaceSettings {
    serde_json::from_value(json!({"program":"adapter"})).unwrap()
}

pub(super) fn surface(allow_text: bool) -> ExternalSurface {
    let settings = ExternalSurfaceSettings {
        allow_control: true,
        allow_text,
        ..settings()
    };
    ExternalSurface::attach(
        tempfile::tempfile().unwrap(),
        BINDING,
        description(),
        &settings,
        250,
    )
    .unwrap()
}

pub(super) fn dispatch(gesture: SurfaceGesture) -> Dispatch {
    Dispatch {
        binding: BINDING,
        observation: ObservationRef {
            surface_id: 3,
            observation_id: 8.try_into().unwrap(),
        },
        step: StepRef {
            origin: ProposalOrigin {
                session_id: "s".into(),
                epoch: ExecutionEpoch(1),
                turn_id: 2,
                generation_id: 4,
            },
            proposal_id: 7,
            step_index: 0,
        },
        gesture,
    }
}

#[test]
fn target_attachment_is_exclusive_and_capture_only_by_default() {
    let target = tempfile::NamedTempFile::new().unwrap();
    let attach = || {
        ExternalSurface::attach(
            target.reopen().unwrap(),
            BINDING,
            description(),
            &settings(),
            250,
        )
    };
    let first = attach().unwrap();
    assert_eq!(first.capabilities().kind, SurfaceKind::ExternalCapture);
    assert_eq!(first.capabilities().gestures, GestureSet::default());
    assert_eq!(first.capabilities().max_hold_ms, 0);
    assert!(
        first
            .validate_dispatch(&dispatch(SurfaceGesture::Move { point: POINT }))
            .is_err()
    );
    assert!(matches!(attach(), Err(RefusalCode::AdapterUnavailable)));
    assert_eq!(
        first.validate_request(&RuntimeMessage::ReleaseAll(BINDING)),
        Ok(())
    );
    assert_eq!(
        first.validate_request(&RuntimeMessage::ReleaseAll(OLD)),
        Err(RefusalCode::SurfaceRevoked)
    );
    drop(first);
    assert!(attach().is_ok());
}

#[test]
fn only_fixed_gestures_and_explicitly_enabled_literal_text_cross_the_wire() {
    let mut description = serde_json::to_value(AdapterMessage::Description(description())).unwrap();
    description["description"]["operations"] = json!([{"name":"invoke"}]);
    assert!(serde_json::from_value::<AdapterMessage>(description).is_err());
    let text = dispatch(SurfaceGesture::Text("Click(1,2)".into()));
    assert_eq!(
        surface(false).validate_dispatch(&text),
        Err(RefusalCode::InputUnavailable)
    );
    assert!(surface(true).validate_dispatch(&text).is_ok());
    let mut wire = serde_json::to_value(RuntimeMessage::Dispatch(text)).unwrap();
    for invalid in [
        json!({"invoke":{"name":"go","args":[]}}),
        json!({"rpc":"run"}),
        json!({"text":{"command":"run"}}),
        json!({"release_all":{}}),
        json!({"move":{"point":POINT, "payload":"raw"}}),
    ] {
        wire["dispatch"]["gesture"] = invalid;
        assert!(serde_json::from_value::<RuntimeMessage>(wire.clone()).is_err());
    }
    wire["dispatch"]["gesture"] = json!({"move":{"point":POINT}});
    wire["dispatch"]["rpc"] = json!({"method":"run"});
    assert!(serde_json::from_value::<RuntimeMessage>(wire).is_err());
}

#[test]
fn invalid_ranges_and_hold_overruns_are_rejected_before_dispatch() {
    use SurfaceGesture::*;
    let surface = surface(false);
    let hold = |duration_ms: u16, a: &str, b: &str| {
        Hold(HoldSpec {
            inputs: HeldGroup::Keys {
                keys: HeldKeys::Two([a.into(), b.into()]),
                modifier: None,
            },
            duration_ms: duration_ms.try_into().unwrap(),
        })
    };
    let button = MouseButton::Left;
    for gesture in [
        Move { point: POINT },
        Click {
            point: POINT,
            button,
            count: 1,
        },
        Drag {
            from: POINT,
            to: POINT,
            button,
        },
        Scroll {
            target: POINT,
            delta: -20,
        },
        Key {
            chord: vec!["Ctrl".into(), "a".into()],
        },
        hold(250, "a", "b"),
    ] {
        let req = dispatch(gesture);
        assert_eq!(surface.validate_dispatch(&req), Ok(()));
        let wire = RuntimeMessage::Dispatch(req);
        let bytes = rmp_serde::to_vec_named(&wire).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<RuntimeMessage>(&bytes).unwrap(),
            wire
        );
    }
    for gesture in [
        Move {
            point: NormPoint {
                x: f64::NAN,
                ..POINT
            },
        },
        Click {
            point: POINT,
            button,
            count: 0,
        },
        Drag {
            from: POINT,
            to: NormPoint { y: 1.1, ..POINT },
            button,
        },
        Scroll {
            target: POINT,
            delta: 0,
        },
        Scroll {
            target: POINT,
            delta: i32::MIN,
        },
        Key { chord: vec![] },
        Key {
            chord: vec!["Invoke('run')".into()],
        },
        hold(251, "a", "b"),
        hold(100, "a", "A"),
        hold(100, "alt", "b"),
    ] {
        assert_eq!(
            surface.validate_dispatch(&dispatch(gesture)),
            Err(RefusalCode::InputUnavailable)
        );
    }
}

fn settlement() -> AdapterSettlement {
    AdapterSettlement {
        step: dispatch(SurfaceGesture::Move { point: POINT }).step,
        application: ApplicationDisposition::Unknown,
        state_revision: 12,
        held_inputs: HeldInputs {
            state: HeldInputState::ReleasePending,
            keys: vec!["a".into()],
            buttons: vec![],
            modifiers: vec![],
            unresolved: vec![],
        },
        feedback: None,
    }
}

struct Wire {
    writes: mpsc::Sender<RuntimeMessage>,
    reads: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
}

impl Helper for Wire {
    fn send(&self, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), HelperError>> {
        Box::pin(async move {
            self.writes
                .send(rmp_serde::from_slice(&bytes).unwrap())
                .await
                .map_err(|_| HelperError::Io)
        })
    }

    fn receive(&self) -> BoxFuture<'_, Result<Vec<u8>, HelperError>> {
        Box::pin(async move {
            self.reads
                .lock()
                .await
                .recv()
                .await
                .ok_or(HelperError::Exited)
        })
    }

    fn cancel(&self) {}
}

fn transport() -> (
    Arc<AdapterDesktop>,
    mpsc::Receiver<RuntimeMessage>,
    mpsc::UnboundedSender<Vec<u8>>,
) {
    let (writes, output) = mpsc::channel(1);
    let (input, reads) = mpsc::unbounded_channel();
    let mut surface = surface(true);
    surface.capabilities.frame_formats.push(FrameFormat::Rept);
    let adapter = AdapterDesktop::start(
        surface,
        Box::new(Wire {
            writes,
            reads: Mutex::new(reads),
        }),
        ControlWatchdog::new(BINDING, Instant::now()),
    );
    (adapter, output, input)
}

#[tokio::test(start_paused = true)]
async fn queued_hold_expires_or_is_cancelled_before_adapter_write() {
    for expire in [true, false] {
        let (adapter, mut output, _input) = transport();
        let hold = dispatch(SurfaceGesture::Hold(HoldSpec {
            inputs: HeldGroup::Keys {
                keys: HeldKeys::One(["a".into()]),
                modifier: None,
            },
            duration_ms: 10.try_into().unwrap(),
        }));
        let step = hold.step.clone();
        // Block the writer behind two records on the one-slot wire.
        let mut prior = step.clone();
        prior.proposal_id -= 1;
        adapter.cancel(&prior);
        adapter.cancel(&prior);
        tokio::task::yield_now().await;
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let deadline = Instant::now() + Duration::from_millis(10);
        let mut down = adapter.dispatch_if(
            hold,
            Box::new(move || !stop.is_cancelled() && Instant::now() < deadline),
        );
        assert!(futures::poll!(&mut down).is_pending());
        if expire {
            tokio::time::advance(Duration::from_millis(15)).await;
        } else {
            cancel.cancel();
        }
        // Reconciliation retains the down receiver while Cancel and Release queue.
        adapter.cancel(&step);
        let mut release = adapter.release_all(BINDING);
        assert!(futures::poll!(&mut release).is_pending());
        for expected in [prior.clone(), prior, step] {
            assert_eq!(
                output.recv().await,
                Some(RuntimeMessage::Cancel {
                    binding: BINDING,
                    step: Some(expected)
                })
            );
        }
        assert_eq!(
            output.recv().await,
            Some(RuntimeMessage::ReleaseAll(BINDING))
        );
        assert!(release.await.unwrap().clear());
        assert_eq!(down.await, Err(RefusalCode::StaleContext));
        assert!(adapter.capabilities().capture);
    }
}

fn frame(input: &mpsc::UnboundedSender<Vec<u8>>, sequence: u64, base: Option<u64>) {
    input
        .send(rmp_serde::to_vec_named(&AdapterMessage::Frame).unwrap())
        .unwrap();
    input.send(frame_record(sequence, base)).unwrap();
}

pub(super) fn frame_record(sequence: u64, base: Option<u64>) -> Vec<u8> {
    let seq = |sequence| FrameSequence {
        stream_generation: 1,
        sequence,
    };
    let metadata = rmp_serde::to_vec_named(&FrameMetadata {
        binding: BINDING,
        frame: seq(sequence),
        bounds: Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        },
        width: 2,
        height: 2,
        source_revision: 1,
        layout_revision: 1,
        repeat_base: base.map(seq),
    })
    .unwrap();
    let mut bytes = (metadata.len() as u16).to_be_bytes().to_vec();
    bytes.extend(metadata);
    if base.is_some() {
        bytes.extend(b"REPT");
    } else {
        bytes.extend(b"RGB3");
        bytes.extend([sequence as u8; 12]);
    }
    bytes
}

#[tokio::test(start_paused = true)]
async fn dropped_capture_skips_its_frame_even_after_heartbeat_echoes() {
    for echoes in [0, 2] {
        let (adapter, mut output, input) = transport();
        let mut first = adapter.observe(Default::default());
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(output.recv().await, Some(RuntimeMessage::Capture(BINDING)));
        drop(first);
        assert!(adapter.capabilities().capture);
        let waiting = adapter.clone();
        let next = tokio::spawn(async move { waiting.observe(Default::default()).await });
        assert_eq!(
            output.recv().await,
            Some(RuntimeMessage::Cancel {
                binding: BINDING,
                step: None
            })
        );
        assert!(!next.is_finished());
        for _ in 0..echoes {
            echo_heartbeat(&mut output, &input).await;
        }
        frame(&input, 1, None);
        assert_eq!(
            next_record(&mut output, &input).await,
            Some(RuntimeMessage::FrameAck(FrameAck::Skipped(FrameSequence {
                stream_generation: 1,
                sequence: 1,
            })))
        );
        assert_eq!(
            next_record(&mut output, &input).await,
            Some(RuntimeMessage::Capture(BINDING))
        );
        frame(&input, 2, None);
        let fresh = next.await.unwrap().unwrap();
        assert_eq!(fresh.observation_id, 1);
        assert_eq!(fresh.frame.get_pixel(0, 0)[0], 2);
        assert!(adapter.capabilities().capture);
    }
}

async fn echo_heartbeat(
    output: &mut mpsc::Receiver<RuntimeMessage>,
    input: &mpsc::UnboundedSender<Vec<u8>>,
) {
    let Some(RuntimeMessage::HealthChallenge(challenge)) = output.recv().await else {
        panic!("expected only heartbeats while awaiting the cancelled frame")
    };
    echo(input, challenge);
}

fn echo(input: &mpsc::UnboundedSender<Vec<u8>>, challenge: Health) {
    input
        .send(rmp_serde::to_vec_named(&AdapterMessage::HealthResponse(challenge)).unwrap())
        .unwrap();
}

// The independent watchdog can tick while frame decoding runs on a blocking worker.
async fn next_record(
    output: &mut mpsc::Receiver<RuntimeMessage>,
    input: &mpsc::UnboundedSender<Vec<u8>>,
) -> Option<RuntimeMessage> {
    tokio::time::timeout(crate::subprocess::ADAPTER_STARTUP_TIMEOUT, async {
        loop {
            match output.recv().await {
                Some(RuntimeMessage::HealthChallenge(challenge)) => {
                    echo(input, challenge);
                    std::thread::sleep(Duration::from_millis(1));
                }
                message => return message,
            }
        }
    })
    .await
    .expect("missing capture or frame ACK")
}

#[tokio::test(start_paused = true)]
async fn cancelled_capture_times_out_despite_healthy_heartbeats_without_a_waiter() {
    for header_only in [false, true] {
        let (adapter, mut output, input) = transport();
        let mut first = adapter.observe_passive(Default::default());
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(output.recv().await, Some(RuntimeMessage::Capture(BINDING)));
        drop(first);
        assert_eq!(
            output.recv().await,
            Some(RuntimeMessage::Cancel {
                binding: BINDING,
                step: None
            })
        );
        let start = Instant::now();
        while start.elapsed() + HEARTBEAT_INTERVAL < Duration::from_secs(3) {
            echo_heartbeat(&mut output, &input).await;
        }
        tokio::time::sleep_until(start + Duration::from_millis(2999)).await;
        assert!(adapter.capabilities().capture);
        if header_only {
            input
                .send(rmp_serde::to_vec_named(&AdapterMessage::Frame).unwrap())
                .unwrap();
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert!(!adapter.capabilities().capture);
        assert!(matches!(
            adapter.observe(Default::default()).await,
            Err(crate::desktop::DesktopError::Preflight(
                RefusalCode::SurfaceRevoked
            ))
        ));
    }
}

#[tokio::test]
async fn dropped_capture_still_acknowledges_an_already_correlated_frame() {
    let (adapter, mut output, input) = transport();
    let mut observation = adapter.observe(Default::default());
    assert!(futures::poll!(&mut observation).is_pending());
    assert_eq!(output.recv().await, Some(RuntimeMessage::Capture(BINDING)));
    frame(&input, 1, None);
    tokio::task::yield_now().await;
    drop(observation);
    assert!(matches!(
        next_record(&mut output, &input).await,
        Some(RuntimeMessage::FrameAck(_))
    ));
    assert!(adapter.capabilities().capture);
}

#[tokio::test]
async fn passive_frame_never_becomes_a_foreground_repeat_base() {
    let (adapter, mut output, input) = transport();
    for (sequence, base) in [(1, None), (2, None), (3, Some(1)), (4, Some(2)), (5, None)] {
        let mut observation = if sequence == 2 {
            adapter.observe_passive(Default::default())
        } else {
            adapter.observe(Default::default())
        };
        assert!(futures::poll!(&mut observation).is_pending());
        assert_eq!(
            next_record(&mut output, &input).await,
            Some(RuntimeMessage::Capture(BINDING))
        );
        frame(&input, sequence, base);
        let Some(RuntimeMessage::FrameAck(ack)) = next_record(&mut output, &input).await else {
            panic!()
        };
        let result = observation.await;
        match sequence {
            1 => assert_eq!(result.unwrap().observation_id, 1),
            2 => {
                assert_eq!(result.unwrap().observation_id, 0);
                assert!(matches!(ack, FrameAck::Skipped(_)));
            }
            3 => {
                let repeated = result.unwrap();
                assert_eq!(repeated.observation_id, 1);
                assert_eq!(repeated.frame.get_pixel(0, 0)[0], 1);
            }
            4 => {
                assert!(result.is_err());
                assert!(matches!(ack, FrameAck::Skipped(_)));
            }
            _ => assert_eq!(result.unwrap().observation_id, 2),
        }
    }
}

#[test]
fn transport_receipt_cannot_substitute_for_settlement_or_release_evidence() {
    let surface = surface(false);
    let mut active = dispatch(SurfaceGesture::Move { point: POINT });
    let mut s = settlement();
    let received = AdapterMessage::Received(s.step.clone());
    assert_eq!(surface.validate_step_reply(&active, &received), Ok(()));
    active.step.proposal_id += 1;
    assert_eq!(
        surface.validate_step_reply(&active, &received),
        Err(RefusalCode::StaleContext)
    );
    assert_eq!(
        surface.validate_step_reply(&active, &AdapterMessage::Settled(s.clone())),
        Err(RefusalCode::StaleContext)
    );
    assert!(
        serde_json::from_value::<AdapterSettlement>(serde_json::to_value(received).unwrap())
            .is_err()
    );
    let mut missing = serde_json::to_value(&s).unwrap();
    missing.as_object_mut().unwrap().remove("held_inputs");
    assert!(serde_json::from_value::<AdapterSettlement>(missing).is_err());
    s.feedback = Some(StateSummary::from([(
        "count".into(),
        Scalar::Number(7.into()),
    )]));
    for application in [
        ApplicationDisposition::Rejected,
        ApplicationDisposition::Applied,
        ApplicationDisposition::Partial,
        ApplicationDisposition::Unknown,
    ] {
        s.application = application;
        let msg = AdapterMessage::Settled(s.clone());
        let bytes = rmp_serde::to_vec_named(&msg).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<AdapterMessage>(&bytes).unwrap(),
            msg
        );
    }
}

#[test]
fn feedback_limits_include_escaping_names_and_structure() {
    let mut value = serde_json::to_value(settlement()).unwrap();
    let repeated = value.to_string().replace("null", r#"{"x":1,"x":2}"#);
    assert!(serde_json::from_str::<AdapterSettlement>(&repeated).is_err());
    let mut fields = StateSummary::new();
    for i in 0..MAX_FEEDBACK_FIELDS {
        fields.insert(i.to_string(), Scalar::Bool(true));
    }
    assert!(validate_summary(&fields).is_ok());
    fields.insert("extra".into(), Scalar::Bool(false));
    for invalid in [
        json!(fields),
        json!({"nested":[1]}),
        json!({"a":{"b":1}}),
        json!({"k":"x".repeat(MAX_FEEDBACK_BYTES-7)}),
        json!({"k":"\n".repeat(2048)}),
    ] {
        value["feedback"] = invalid;
        assert!(serde_json::from_value::<AdapterSettlement>(value.clone()).is_err());
    }
    value["feedback"] = json!({"k":"x".repeat(MAX_FEEDBACK_BYTES-8)});
    assert_eq!(
        serde_json::to_vec(&value["feedback"]).unwrap().len(),
        MAX_FEEDBACK_BYTES
    );
    assert!(serde_json::from_value::<AdapterSettlement>(value).is_ok());
}

#[test]
fn invalidation_matches_exact_binding_step_observation_and_revision() {
    let surface = surface(false);
    let active = dispatch(SurfaceGesture::Move { point: POINT });
    let mut scene = SceneInvalidated {
        observation: active.observation,
        step: active.step.clone(),
        source_revision: 10,
    };
    assert_eq!(
        surface.invalidation(BINDING, &scene, &active, 10),
        Ok(InterventionKind::Superseded {
            reason: SupersessionReason::SceneInvalidated,
            retired_origin: active.step.origin.clone(),
        })
    );
    assert_eq!(
        surface.invalidation(OLD, &scene, &active, 10),
        Err(RefusalCode::SurfaceRevoked)
    );
    assert!(surface.invalidation(BINDING, &scene, &active, 11).is_err());
    scene.observation.observation_id = 9.try_into().unwrap();
    assert!(surface.invalidation(BINDING, &scene, &active, 10).is_err());
    scene.observation = active.observation;
    scene.step.origin.generation_id += 1;
    assert!(surface.invalidation(BINDING, &scene, &active, 10).is_err());
    assert!(surface.operator(OLD, 1).is_err());
    assert_eq!(
        surface.operator(BINDING, 1),
        Ok(InterventionOrigin::ExternalOperator {
            binding: BINDING,
            report_id: 1
        })
    );
}

#[test]
fn watchdog_challenges_every_25ms_and_fences_at_75ms_without_a_fresh_echo() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut guard = ControlWatchdog::new(BINDING, start);
    let mut adapter = ControlWatchdog::new(BINDING, start);
    assert_eq!(guard.poll(at(24)), Ok(None));
    let first = guard.poll(at(25)).unwrap().unwrap();
    assert!(
        guard
            .respond(
                Health {
                    binding: OLD,
                    ..first
                },
                at(26)
            )
            .is_err()
    );
    let echo = adapter.echo(first, at(26)).unwrap();
    assert!(guard.respond(echo, at(27)).is_ok());
    assert!(guard.respond(first, at(49)).is_err());
    let second = guard.poll(at(50)).unwrap().unwrap();
    assert_ne!(first, second);
    assert_eq!(
        adapter.echo(second, at(101)),
        Err(RefusalCode::SurfaceRevoked)
    );
    assert!(!guard.control_lost(at(101)));
    assert_eq!(guard.poll(at(102)), Err(RefusalCode::SurfaceRevoked));
    assert!(guard.respond(second, at(103)).is_err());
    assert!(guard.control_lost(at(104)));
}
