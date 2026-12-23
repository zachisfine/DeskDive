use std::time::Duration;

use super::{ExternalRequest as R, ExternalTurnState::*, RequestState::*, *};
use crate::{
    control::{Action, Authority, ExecutionEpoch, HeldInputs},
    host::{Plan, SubmissionOutcome},
    models::Target,
};
use serde_json::json;

fn caps() -> HostCapabilities {
    HostCapabilities {
        instance_id: uuid::Uuid::new_v4(),
        client_scope: ClientId(uuid::Uuid::nil()),
        surface: SurfaceCapabilities {
            kind: SurfaceKind::Native,
            binding_generation: 1,
            gestures: GestureSet {
                hold: true,
                ..Default::default()
            },
            max_hold_ms: 250,
            frame_formats: vec![],
            regions: vec![],
        },
        operations: HostOperations {
            observe: true,
            semantic_only: true,
            act: true,
            release: true,
            annotate: true,
            external_turn: true,
            take_command: true,
            get_result: true,
            ..Default::default()
        },
        intervention: true,
        confirmation: true,
        preflight: true,
        action_admission: true,
        text_entry: true,
    }
}

fn setup() -> (ExternalRegistry, ClientId, Instant) {
    let now = Instant::now();
    let capabilities = caps();
    let instance_id = capabilities.instance_id;
    let mut registry = ExternalRegistry::new("s".into(), capabilities);
    let ExternalRoute::Reply(ExternalReply::Registered(c)) =
        registry.prepare(R::RegisterClient, now).unwrap()
    else {
        panic!()
    };
    assert_eq!(c.instance_id, instance_id);
    (registry, c.client_scope, now)
}

fn result(reg: &mut ExternalRegistry, req: R, now: Instant) -> RequestState {
    let ExternalRoute::Reply(ExternalReply::Result(state)) = reg.prepare(req, now).unwrap() else {
        panic!("unexpected dispatch")
    };
    state
}

fn reserve(reg: &mut ExternalRegistry, req: R, now: Instant) -> CanonicalMutation {
    let ExternalRoute::Reserved { mutation, .. } = reg.prepare(req, now).unwrap() else {
        panic!("expected a new reservation")
    };
    mutation
}

fn begin(reg: &mut ExternalRegistry, client: ClientId, now: Instant) {
    let request_id = RequestId(1);
    let req = R::BeginTurn { client, request_id };
    reserve(reg, req.clone(), now);
    assert_eq!(result(reg, req.clone(), now), Pending);
    let origin = ProposalOrigin {
        session_id: "s".into(),
        epoch: ExecutionEpoch(1),
        generation_id: 2,
        turn_id: 8,
    };
    let state = reg.begin_turn(client, request_id, now, || Ok(origin.clone()));
    assert_eq!(state, Begun(origin));
    assert_eq!(result(reg, req, now), state);
    assert_eq!(
        reg.begin_turn(client, request_id, now, || panic!("duplicate allocation")),
        state
    );
}

#[test]
fn finish_requires_idle_turn_and_reconciled_inputs() {
    use crate::control::{
        HeldInputState::*,
        HoldState::{Free, Released, Releasing},
    };
    let (mut reg, client, now) = setup();
    begin(&mut reg, client, now);
    let finish = |reg: &mut ExternalRegistry, n, hold, state| {
        let request_id = RequestId(n);
        reserve(
            reg,
            R::Finish {
                client,
                request_id,
                turn_id: 8,
            },
            now,
        );
        let held = HeldInputs {
            state,
            keys: vec![],
            buttons: vec![],
            modifiers: vec![],
            unresolved: vec![],
        };
        reg.finish(client, request_id, hold, &held, now)
    };
    let busy = Refused(RefusalCode::InputUnavailable);
    reg.transition(client, 8, Working, Executing, now).unwrap();
    assert_eq!(finish(&mut reg, 2, Free, Known), busy);
    let review = Reviewing(ReviewId(4));
    reg.transition(client, 8, Executing, review, now).unwrap();
    assert_eq!(finish(&mut reg, 3, Free, Known), busy);
    assert!(
        reg.transition(client, 8, Reviewing(ReviewId(3)), Working, now)
            .is_err()
    );
    reg.transition(client, 8, review, Working, now).unwrap();
    assert_eq!(finish(&mut reg, 4, Releasing, Known), busy);
    assert_eq!(finish(&mut reg, 5, Free, ReleasePending), busy);
    assert_eq!(finish(&mut reg, 6, Free, Unknown), busy);
    assert_eq!(finish(&mut reg, 7, Released, Known), Completed);
    assert_eq!(reg.turn().unwrap().state, Finished);
    assert!(reg.transition(client, 8, Finished, Executing, now).is_err());
}

#[test]
fn expiry_cancels_coordination_while_paused_and_retires_the_registration() {
    let (mut reg, client, now) = setup();
    let mut authority = Authority::new();
    begin(&mut reg, client, now);
    assert!(authority.current_owner().is_none());
    authority.revoke();
    let timeout = Duration::from_secs(10);
    reg.expire_inactive(now + timeout, timeout);
    let turn = reg.turn().unwrap();
    assert_eq!(turn.state, Cancelled);
    assert!(!authority.is_active());
    assert!(!authority.permits(&turn.origin));
    assert_eq!(
        reg.get_result(client, RequestId(1)),
        Refused(RefusalCode::ResultUnavailable)
    );
    assert!(
        reg.prepare(
            R::BeginTurn {
                client,
                request_id: RequestId(2)
            },
            now + timeout
        )
        .is_err()
    );
}

#[test]
fn priority_release_is_bound_to_the_registered_client_and_turn() {
    let (mut reg, client, now) = setup();
    let other = reg.register_client(now).client_scope;
    begin(&mut reg, client, now);
    reg.transition(client, 8, Working, Executing, now).unwrap();
    let step = StepRef {
        origin: reg.turn().unwrap().origin.clone(),
        proposal_id: 1,
        step_index: 0,
    };
    let release = |client| R::Release {
        client,
        request_id: RequestId(2),
        step: step.clone(),
    };
    assert_eq!(
        result(&mut reg, release(other), now),
        Refused(RefusalCode::StaleContext)
    );
    assert_eq!(
        reserve(&mut reg, release(client), now),
        CanonicalMutation::Release(step.clone())
    );
    assert_eq!(result(&mut reg, release(client), now), Pending);
    assert_eq!(reg.turn().unwrap().state, Executing);
    let mut restarted = ExternalRegistry::new("s".into(), caps());
    assert!(restarted.prepare(release(client), now).is_err());
    assert_eq!(
        restarted.get_result(client, RequestId(2)),
        Refused(RefusalCode::ResultUnavailable)
    );
}

#[test]
fn hud_handoff_is_consumed_once_by_the_selected_recipient() {
    let (mut reg, a, now) = setup();
    let b = reg.register_client(now).client_scope;
    let take = |client, n| R::TakeCommand {
        client,
        request_id: RequestId(n),
    };
    reg.handoff(CommandDestination::External(a), "private".into())
        .unwrap();
    assert_eq!(reg.take_local_command(), None);
    assert_eq!(result(&mut reg, take(b, 1), now), Command(None));
    assert_eq!(
        result(&mut reg, take(a, 1), now),
        Command(Some("private".into()))
    );
    assert_eq!(result(&mut reg, take(a, 2), now), Command(None));
    assert_eq!(reg.get_result(b, RequestId(1)), Command(None));
    reg.handoff(CommandDestination::LocalBrain, "local".into())
        .unwrap();
    assert_eq!(result(&mut reg, take(b, 2), now), Command(None));
    assert_eq!(reg.take_local_command().as_deref(), Some("local"));
    assert!(reg.take_local_command().is_none());
    reg.handoff(CommandDestination::External(a), "discard".into())
        .unwrap();
    reg.prepare(R::RetireClient { client: a }, now).unwrap();
    assert!(reg.prepare(take(a, 3), now).is_err());
    assert_eq!(
        reg.get_result(a, RequestId(1)),
        Refused(RefusalCode::ResultUnavailable)
    );
    assert_eq!(result(&mut reg, take(b, 3), now), Command(None));
}

#[test]
fn semantic_only_checks_selectors_and_negotiation_before_routing() {
    let (mut reg, client, now) = setup();
    let semantic = json!({"observe":{"client":client, "include_image":false}});
    for (key, value) in [
        ("monitor_id", json!("display")),
        ("roi", json!({"x":0,"y":0,"width":10,"height":20})),
        ("max_size", json!([1, 2])),
        ("since_observation_id", json!("0")),
    ] {
        let mut req = semantic.clone();
        req["observe"][key] = value;
        assert!(matches!(
            reg.prepare(serde_json::from_value(req).unwrap(), now),
            Err(HostError::Invalid(_))
        ));
    }
    assert!(
        matches!(reg.prepare(serde_json::from_value(semantic.clone()).unwrap(), now),
        Ok(ExternalRoute::SemanticOnly(id)) if id == client)
    );
    let mut unsupported = caps();
    unsupported.operations.semantic_only = false;
    let mut reg = ExternalRegistry::new("s".into(), unsupported);
    let id = reg.register_client(now).client_scope;
    let req =
        serde_json::from_value(json!({"observe":{"client":id,"include_image":false}})).unwrap();
    assert!(matches!(
        reg.prepare(req, now),
        Err(HostError::Unavailable(_))
    ));
    let req = serde_json::from_value(json!({"observe":{"client":id}})).unwrap();
    assert!(matches!(
        reg.prepare(req, now),
        Ok(ExternalRoute::Forward(R::Observe {
            include_image: true,
            ..
        }))
    ));
}

#[test]
fn hold_needs_priority_release_and_external_capture_cannot_offer_control() {
    let mut c = caps();
    c.operations.release = false;
    let negotiated = c.for_client(c.client_scope);
    assert!(!negotiated.surface.gestures.hold);
    assert_eq!(negotiated.surface.max_hold_ms, 0);
    c.surface.kind = SurfaceKind::ExternalCapture;
    let negotiated = c.for_client(c.client_scope);
    assert!(!negotiated.operations.semantic_only);
    assert!(!negotiated.operations.act);
    assert!(!negotiated.action_admission);
    assert!(!negotiated.text_entry);
}

fn observation() -> ObservationRef {
    ObservationRef {
        surface_id: 1,
        observation_id: 3.try_into().unwrap(),
    }
}

fn act(client: ClientId, id: u64, action: Action) -> R {
    R::Act {
        client,
        request_id: RequestId(id),
        action: ActRequest {
            observation: observation(),
            coordinates: CoordinateSpace::default(),
            action: ExternalAction::Update(Update::Ready(action)),
            options: SubmitOptions::default(),
        },
    }
}

#[test]
fn exact_replay_reuses_defaults_implicit_evidence_and_typed_outcomes() {
    let (mut reg, client, now) = setup();
    let request_id = RequestId(3);
    let move_to = |x| {
        act(
            client,
            3,
            Action::Move {
                target: Target::Point(NormPoint { x, y: 0.4 }),
            },
        )
    };
    let mut wire = serde_json::to_value(move_to(-0.0)).unwrap();
    let body = wire["act"]["action"].as_object_mut().unwrap();
    body.remove("coordinates");
    body.remove("options");
    let first = serde_json::from_value(wire).unwrap();
    let canonical = reserve(&mut reg, first, now);
    let CanonicalMutation::Act(a) = canonical else {
        panic!()
    };
    let ExternalAction::Update(Update::Ready(Action::Move {
        target: Target::Point(p),
    })) = a.action
    else {
        panic!()
    };
    assert_eq!(p.x.to_bits(), 0.0_f64.to_bits());
    assert_eq!(
        reg.resolve_observation(client, request_id, None, || panic!("resolved twice")),
        Ok(observation())
    );
    assert_eq!(result(&mut reg, move_to(0.0), now), Pending);
    assert_eq!(
        result(&mut reg, move_to(f64::EPSILON), now),
        Refused(RefusalCode::IdempotencyConflict)
    );
    let reply = Submitted(Box::new(SubmitReply {
        outcome: SubmissionOutcome::Planned(Plan {
            observation_id: Some(3),
            planned_steps: Some(1),
            label: None,
        }),
        observation: None,
    }));
    reg.settle(client, request_id, reply.clone());
    assert_eq!(
        result(&mut reg, R::GetResult { client, request_id }, now),
        reply
    );
    assert_eq!(result(&mut reg, move_to(-0.0), now), reply);
    assert_eq!(
        result(
            &mut reg,
            R::GetResult {
                client,
                request_id: RequestId(50)
            },
            now
        ),
        Refused(RefusalCode::ResultUnavailable)
    );
    assert!(
        reg.prepare(
            act(
                client,
                4,
                Action::Move {
                    target: Target::Point(NormPoint {
                        x: f64::NAN,
                        y: 0.0
                    })
                }
            ),
            now
        )
        .is_err()
    );
    reserve(&mut reg, act(client, 4, Action::Clear), now);
}

#[test]
fn aliases_and_backspace_are_normalized_without_folding_literal_text() {
    let (mut reg, client, now) = setup();
    let key = |names: &[&str]| Action::Key {
        chord: names.iter().map(|s| s.to_string()).collect(),
    };
    reserve(&mut reg, act(client, 1, Action::Text("\x08".into())), now);
    for form in ["\x08", "Backspace", "backspace"] {
        assert_eq!(result(&mut reg, act(client, 1, key(&[form])), now), Pending);
    }
    reserve(&mut reg, act(client, 2, key(&["Ctrl", "DEL"])), now);
    assert_eq!(
        result(&mut reg, act(client, 2, key(&["Control", "Delete"])), now),
        Pending
    );
    reserve(&mut reg, act(client, 3, Action::Text("A".into())), now);
    assert_eq!(
        result(&mut reg, act(client, 3, Action::Text("a".into())), now),
        Refused(RefusalCode::IdempotencyConflict)
    );
}

#[test]
fn eviction_and_protection_never_reopen_old_ids() {
    let (mut reg, client, now) = setup();
    let unavailable = Refused(RefusalCode::ResultUnavailable);
    let text = |id, n| act(client, id, Action::Text("x".repeat(n)));
    for id in 1..=MAX_REQUEST_RECORDS as u64 + 1 {
        reserve(&mut reg, text(id, 1), now);
        reg.settle(client, RequestId(id), Completed);
    }
    assert_eq!(result(&mut reg, text(1, 1), now), unavailable);
    let id = MAX_REQUEST_RECORDS as u64 + 10;
    for i in id..=id + 1 {
        reserve(&mut reg, text(i, MAX_REQUEST_BYTES / 2), now);
        reg.settle(client, RequestId(i), Completed);
    }
    assert_eq!(reg.get_result(client, RequestId(id)), unavailable);
    assert_eq!(reg.get_result(client, RequestId(id + 1)), Completed);
    assert_eq!(result(&mut reg, text(id - 1, 1), now), unavailable);
    assert!(
        reg.prepare(text(id + 2, MAX_REQUEST_BYTES + 1), now)
            .is_err()
    );
    reserve(&mut reg, text(id + 3, 7), now);
    reg.settle(
        client,
        RequestId(id + 3),
        Refused(RefusalCode::ProtectedEntry),
    );
    assert_eq!(reg.get_result(client, RequestId(id + 3)), unavailable);
    assert_eq!(result(&mut reg, text(id + 3, 7), now), unavailable);
    reserve(&mut reg, text(id + 4, 7), now);
    reg.forget_protected(client, RequestId(id + 4));
    reg.settle(client, RequestId(id + 4), Completed);
    assert_eq!(result(&mut reg, text(id + 4, 8), now), unavailable);
    reg.forget_protected(client, RequestId(id + 5));
    assert_eq!(result(&mut reg, text(id + 5, 1), now), unavailable);
}

#[test]
fn byte_cap_counts_chord_slots_and_settled_replies() {
    let (mut reg, client, now) = setup();
    let chord = vec!["a".to_string(); MAX_REQUEST_BYTES / size_of::<String>() + 1];
    let req = act(client, 1, Action::Key { chord });
    assert!(rmp_serde::to_vec_named(&req).unwrap().len() < MAX_REQUEST_BYTES);
    assert!(matches!(reg.prepare(req, now), Err(HostError::Invalid(_))));

    let req = act(client, 2, Action::Clear);
    reserve(&mut reg, req.clone(), now);
    let reply = SubmitReply {
        outcome: SubmissionOutcome::Planned(Plan {
            observation_id: None,
            planned_steps: None,
            label: Some("x".repeat(MAX_REQUEST_BYTES)),
        }),
        observation: None,
    };
    reg.settle(client, RequestId(2), Submitted(Box::new(reply)));
    assert_eq!(
        result(&mut reg, req, now),
        Refused(RefusalCode::ResultUnavailable)
    );
}
