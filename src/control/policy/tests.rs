use super::*;
use crate::{
    config::PolicySettings,
    control::{
        AdmissionDecision::*, EntryEvidenceRef, ExecutionEpoch, HeldGroup, HeldKeys, HoldSpec,
        ProposalOrigin, SurfaceBindingRef, SurfaceGesture,
    },
    desktop::{
        EntryReason, EntrySource, EntryState, NormPoint, ObservationRef, SurfaceEvidence,
        WindowIdentity,
    },
};
use PolicyDecision::*;
use PolicyReason::*;

mod evaluator;

fn gate() -> PolicyGate {
    PolicyGate {
        settings: PolicySettings::default(),
        revision: 7,
    }
}

fn window(app: &str) -> WindowIdentity {
    WindowIdentity {
        id: "w".into(),
        app: Some(app.into()),
        process_id: Some(23),
        lifetime: Some("first".into()),
    }
}

fn hold() -> HoldSpec {
    HoldSpec {
        duration_ms: 20.try_into().unwrap(),
        inputs: HeldGroup::Keys {
            keys: HeldKeys::One(["Left".into()]),
            modifier: None,
        },
    }
}

async fn local(gate: &PolicyGate, state: &mut PolicyState, req: PolicyRequest) -> PolicyDecision {
    gate.evaluate(state, req, None, CancellationToken::new())
        .await
        .decision()
}

fn request(action: PolicyAction) -> PolicyRequest {
    PolicyRequest {
        step: StepRef {
            origin: ProposalOrigin {
                session_id: "session".into(),
                epoch: ExecutionEpoch(1),
                generation_id: 2,
                turn_id: 3,
            },
            proposal_id: 4,
            step_index: 0,
        },
        action,
        target: TargetBinding {
            observation: ObservationRef {
                surface_id: 1,
                observation_id: 5.try_into().unwrap(),
            },
            evidence: SurfaceEvidence {
                binding: SurfaceBindingRef {
                    surface_id: 1,
                    binding_generation: 2,
                },
                topology_revision: 1,
                layout_revision: 1,
                source_revision: 1,
                foreground: Some(window("editor")),
                geometry: None,
                hit: None,
            },
            anchor: None,
        },
        destination: None,
        entry: None,
        expires_at: Instant::now() + std::time::Duration::from_secs(2),
    }
}

fn entry(source: EntrySource, state: EntryState, time: u64) -> EntryEvidence {
    EntryEvidence {
        window: Some(window("editor")),
        sample: EntryEvidenceRef {
            sampled_mono_us: time,
            source,
            state,
            reason: match state {
                EntryState::Unavailable => Some(EntryReason::Timeout),
                EntryState::UnknownFocus => Some(EntryReason::NoValue),
                _ => None,
            },
        },
    }
}

#[tokio::test]
async fn entry_policy_preserves_platform_floors_and_strict_overrides_review() {
    let mut gate = gate();
    let mut req = request(PolicyAction::Native(ResolvedStep::Text("x".into())));
    for (platform, source) in [
        (EntryPlatform::MacOs, EntrySource::Ax),
        (EntryPlatform::Windows, EntrySource::Uia),
        (EntryPlatform::Linux, EntrySource::AtSpi),
    ] {
        for strict in [false, true] {
            gate.settings.require_verified_non_protected_entry = strict;
            let mut state = PolicyState {
                platform,
                ..Default::default()
            };
            let unavailable = if strict || platform == EntryPlatform::MacOs {
                Deny(EntryEvidenceRequired)
            } else {
                Pass
            };
            req.entry = None;
            assert_eq!(local(&gate, &mut state, req.clone()).await, unavailable);
            req.entry = Some(entry(source, EntryState::Unavailable, 1));
            assert_eq!(local(&gate, &mut state, req.clone()).await, unavailable);
            req.entry = Some(entry(source, EntryState::Clear, 2));
            assert_eq!(local(&gate, &mut state, req.clone()).await, Pass);
            req.entry = Some(entry(source, EntryState::UnknownFocus, 3));
            assert_eq!(
                local(&gate, &mut state, req.clone()).await,
                Deny(EntryEvidenceRequired)
            );
            state.unknown_text_focus = UnknownTextFocus::Confirm;
            let expected = if platform == EntryPlatform::MacOs && !strict {
                RequireReview {
                    source: ReviewSource::EntryEvidence,
                    reason: ReviewReason::UnknownFocus,
                }
            } else {
                Deny(EntryEvidenceRequired)
            };
            assert_eq!(local(&gate, &mut state, req.clone()).await, expected);
            req.entry.as_mut().unwrap().sample.reason = Some(EntryReason::QueryFailed);
            assert_eq!(
                local(&gate, &mut state, req.clone()).await,
                Deny(EntryEvidenceRequired)
            );
            req.entry = Some(entry(source, EntryState::Protected, 4));
            assert_eq!(
                local(&gate, &mut state, req.clone()).await,
                Deny(ProtectedEntry)
            );
        }
    }
}

#[tokio::test]
async fn protection_survives_timeouts_for_the_same_window_until_newer_clear_evidence() {
    let gate = gate();
    let mut state = PolicyState {
        platform: EntryPlatform::Windows,
        ..Default::default()
    };
    let mut req = request(PolicyAction::Native(ResolvedStep::Text("x".into())));
    req.entry = Some(entry(EntrySource::Uia, EntryState::Protected, 10));
    assert_eq!(
        local(&gate, &mut state, req.clone()).await,
        Deny(ProtectedEntry)
    );
    req.entry = Some(entry(EntrySource::Uia, EntryState::Unavailable, 11));
    req.entry.as_mut().unwrap().window = None;
    req.target.observation.observation_id = 6.try_into().unwrap();
    for chord in [vec!["x"], vec!["Ctrl", "v"], vec!["Shift", "Insert"]] {
        req.action = PolicyAction::Native(ResolvedStep::Key {
            chord: chord.into_iter().map(String::from).collect(),
        });
        assert_eq!(
            local(&gate, &mut state, req.clone()).await,
            Deny(ProtectedEntry)
        );
    }
    let mut other = req.clone();
    other.target.evidence.binding.binding_generation += 1;
    assert_eq!(local(&gate, &mut state, other).await, Pass);
    req.entry = None;
    assert_eq!(
        local(&gate, &mut state, req.clone()).await,
        Deny(ProtectedEntry)
    );
    req.entry = Some(entry(EntrySource::Uia, EntryState::Clear, 9));
    assert_eq!(
        local(&gate, &mut state, req.clone()).await,
        Deny(ProtectedEntry)
    );
    req.entry = Some(entry(EntrySource::Uia, EntryState::Clear, 12));
    assert_eq!(local(&gate, &mut state, req).await, Pass);
}

#[tokio::test]
async fn review_cannot_reuse_an_unchanged_probe_after_a_positive_finding() {
    let gate = gate();
    let mut state = PolicyState {
        platform: EntryPlatform::Linux,
        ..Default::default()
    };
    let mut printable = hold();
    printable.inputs = HeldGroup::Keys {
        keys: HeldKeys::One(["x".into()]),
        modifier: None,
    };
    let mut req = request(PolicyAction::External(SurfaceGesture::Hold(printable)));
    req.entry = Some(entry(EntrySource::AtSpi, EntryState::Unavailable, 1));
    let bound = gate
        .evaluate(&mut state, req.clone(), None, CancellationToken::new())
        .await;
    assert_eq!(bound.decision(), Pass);
    let mut live = req.clone();
    live.entry = Some(entry(EntrySource::AtSpi, EntryState::Protected, 2));
    for evidence in [&live, &req] {
        assert_eq!(
            gate.recheck(&mut state, &bound, evidence),
            Err(RefusalCode::ProtectedEntry)
        );
    }
}

#[tokio::test]
async fn url_allowlist_checks_only_explicit_open_url_destinations() {
    let mut gate = gate();
    gate.settings.allowed_url_hosts.push("Docs.Example".into());
    let mut state = PolicyState {
        platform: EntryPlatform::Linux,
        ..Default::default()
    };
    for (step, expected) in [
        (
            ResolvedStep::OpenUrl("https://docs.example:443/a?q=x".into()),
            Pass,
        ),
        (
            ResolvedStep::OpenUrl("https://docs.example@other.example".into()),
            Deny(UrlHostNotAllowed),
        ),
        (
            ResolvedStep::OpenUrl("https://sub.docs.example".into()),
            Deny(UrlHostNotAllowed),
        ),
        (
            ResolvedStep::OpenUrl("not a URL".into()),
            Deny(IdentityUnavailable),
        ),
        (ResolvedStep::Text("https://other.example".into()), Pass),
        (ResolvedStep::LaunchApp("browser".into()), Pass),
    ] {
        let req = request(PolicyAction::Native(step));
        let bound = gate
            .evaluate(&mut state, req, None, CancellationToken::new())
            .await;
        assert_eq!(bound.decision(), expected);
    }
}

#[test]
fn policy_only_tightens_safety_admission() {
    let review = Review { review_id: 42 };
    assert_eq!(Pass.restrict(Allow, None), Ok(Allow));
    assert_eq!(
        PolicyDecision::RequireReview.restrict(Allow, Some(42)),
        Ok(review.clone())
    );
    for decision in [Pass, PolicyDecision::RequireReview] {
        assert_eq!(
            decision.restrict(review.clone(), Some(99)),
            Ok(review.clone())
        );
        assert_eq!(
            decision.restrict(review.clone(), None),
            Err(RefusalCode::ConfirmationUnavailable)
        );
    }
    for base in [Allow, review] {
        assert_eq!(
            Deny(ExternalDenied).restrict(base, Some(42)),
            Err(RefusalCode::PolicyDenied)
        );
    }
    for blocked in [
        Block("input_unavailable".into()),
        Block("still disabled".into()),
        RepeatBlocked,
    ] {
        for decision in [Pass, PolicyDecision::RequireReview, Deny(ExternalDenied)] {
            assert_eq!(
                decision.restrict(blocked.clone(), Some(42)),
                Ok(blocked.clone())
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn decisions_expire_and_cannot_transfer_to_another_step_effect_or_binding() {
    let mut gate = gate();
    let mut state = PolicyState {
        platform: EntryPlatform::Linux,
        ..Default::default()
    };
    let req = request(PolicyAction::Native(ResolvedStep::Text("x".into())));
    let bound = gate
        .evaluate(&mut state, req.clone(), None, CancellationToken::new())
        .await;
    assert_eq!(gate.recheck(&mut state, &bound, &req), Ok(Pass));

    let mut changed = req.clone();
    changed.step.step_index += 1;
    assert_eq!(
        gate.recheck(&mut state, &bound, &changed),
        Err(RefusalCode::StaleContext)
    );
    changed = req.clone();
    changed.action = PolicyAction::External(SurfaceGesture::Text("x".into()));
    assert_eq!(
        gate.recheck(&mut state, &bound, &changed),
        Err(RefusalCode::StaleContext)
    );
    changed = req.clone();
    changed
        .target
        .evidence
        .foreground
        .as_mut()
        .unwrap()
        .lifetime = Some("second".into());
    assert_eq!(
        gate.recheck(&mut state, &bound, &changed),
        Err(RefusalCode::StaleTarget)
    );
    changed = req.clone();
    changed.target.evidence.binding.binding_generation += 1;
    assert_eq!(
        gate.recheck(&mut state, &bound, &changed),
        Err(RefusalCode::StaleTarget)
    );
    changed = req.clone();
    changed.target.evidence.layout_revision += 1;
    assert_eq!(
        gate.recheck(&mut state, &bound, &changed),
        Err(RefusalCode::StaleTarget)
    );
    gate.revision += 1;
    assert_eq!(
        gate.recheck(&mut state, &bound, &req),
        Err(RefusalCode::StaleContext)
    );
    gate.revision -= 1;
    tokio::time::sleep_until(req.expires_at).await;
    assert_eq!(bound.decision(), Deny(Expired));
    assert_eq!(
        gate.recheck(&mut state, &bound, &req),
        Err(RefusalCode::StaleContext)
    );
    let expired = gate
        .evaluate(&mut state, req, None, CancellationToken::new())
        .await;
    assert_eq!(expired.decision(), Deny(Expired));
}

#[tokio::test]
async fn app_rules_require_the_actual_destination_and_denial_wins() {
    let mut gate = gate();
    gate.settings.allowed_apps = vec!["editor".into(), "blocked".into()];
    let mut state = PolicyState::default();
    state.config.denied_apps.push("blocked".into());
    let mut req = request(PolicyAction::Native(ResolvedStep::FocusWindow(
        "editor".into(),
    )));
    assert_eq!(
        local(&gate, &mut state, req.clone()).await,
        Deny(IdentityUnavailable)
    );
    req.destination = Some(window("blocked"));
    assert_eq!(
        local(&gate, &mut state, req.clone()).await,
        Deny(AppNotAllowed)
    );
    req.destination = Some(window("editor"));
    assert_eq!(local(&gate, &mut state, req.clone()).await, Pass);
    req.action = PolicyAction::Native(ResolvedStep::LaunchApp("other".into()));
    assert_eq!(
        local(&gate, &mut state, req.clone()).await,
        Deny(AppNotAllowed)
    );
    req.action = PolicyAction::Hold(hold());
    req.target.evidence.foreground = None;
    assert_eq!(
        local(&gate, &mut state, req.clone()).await,
        Deny(IdentityUnavailable)
    );
    req.target.evidence.foreground = Some(window("  "));
    assert_eq!(
        local(&gate, &mut state, req).await,
        Deny(IdentityUnavailable)
    );
}

#[tokio::test]
async fn keyboard_targets_the_foreground_and_pointer_input_requires_a_hit() {
    let mut gate = gate();
    gate.settings.allowed_apps.push("editor".into());
    let mut state = PolicyState::default();
    let mut req = request(PolicyAction::Native(ResolvedStep::Key {
        chord: vec!["Left".into()],
    }));
    req.target.anchor = Some((10, 10));
    req.target.evidence.hit = Some(window("editor"));
    req.target.evidence.foreground = Some(window("other"));
    assert_eq!(
        local(&gate, &mut state, req.clone()).await,
        Deny(AppNotAllowed)
    );

    req.action = PolicyAction::External(SurfaceGesture::Scroll {
        target: NormPoint { x: 0.5, y: 0.5 },
        delta: 1,
    });
    assert_eq!(local(&gate, &mut state, req.clone()).await, Pass);
    req.target.evidence.foreground = Some(window("editor"));
    req.target.anchor = None;
    req.target.evidence.hit = None;
    assert_eq!(
        local(&gate, &mut state, req).await,
        Deny(IdentityUnavailable)
    );
}

#[tokio::test]
async fn action_rules_cover_all_effects_and_both_kinds_of_hold() {
    let gate = gate();
    let mut state = PolicyState::default();
    for (action, effect, class) in [
        (
            PolicyAction::ReadOnly,
            Effect::ReadOnly,
            ActionClass::ReadOnly,
        ),
        (
            PolicyAction::Hold(hold()),
            Effect::DesktopInput,
            ActionClass::Hold,
        ),
        (
            PolicyAction::External(SurfaceGesture::Hold(hold())),
            Effect::ExternalInput,
            ActionClass::Hold,
        ),
        (
            PolicyAction::Native(ResolvedStep::StillExport),
            Effect::StillExport,
            ActionClass::StillExport,
        ),
    ] {
        assert_eq!(action.classification(), Some((effect, class)));
        let req = request(action);
        state.config.review_actions = vec![class];
        assert_eq!(
            local(&gate, &mut state, req.clone()).await,
            RequireReview {
                source: ReviewSource::LocalPolicy,
                reason: ReviewReason::ActionRestricted
            }
        );
        state.config.denied_actions.push(class);
        assert_eq!(local(&gate, &mut state, req).await, Deny(ActionNotAllowed));
        state.config.denied_actions.clear();
    }
}
