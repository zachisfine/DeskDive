#[path = "../src/desktop/macos/protected.rs"]
mod protected;
#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    control::*,
    desktop::*,
    host::{Host, LocalHost, ObserveResult},
    models::{decider::Decision, *},
    overlay::{NoopOverlay, OverlayEvent, PillState},
    session_events::{SessionEventStream, SessionFact},
    ui_copy::ERR_DRIFT_CANCELLED,
};
use futures::{StreamExt, channel::mpsc, future::BoxFuture, stream::BoxStream};
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use support::{Harness, config, envelope};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

type Monitor = mpsc::UnboundedReceiver<Result<InputEvent, DesktopError>>;

#[derive(Default)]
struct Desktop {
    io: Arc<Harness>,
    monitors: Mutex<Vec<Monitor>>,
    requests: Mutex<Vec<CaptureRequest>>,
    bounds_queue: Mutex<std::collections::VecDeque<Rect>>,
    display_layout: Mutex<Vec<MonitorInfo>>,
    focus: Option<(&'static str, &'static str, Option<bool>)>,
    entry: Mutex<Option<TextEntryEvidence>>,
    entry_samples: Mutex<std::collections::VecDeque<TextEntryEvidence>>,
    entry_source: Option<InterventionSource>,
    keyboard: bool,
    hit_started: Option<tokio::sync::Notify>,
}

impl DesktopBackend for Desktop {
    fn hit_window(&self, _: (i32, i32), window: &WindowIdentity) -> Option<WindowIdentity> {
        if let Some(started) = &self.hit_started {
            started.notify_one();
            std::thread::sleep(Duration::from_millis(400));
            return Some(window.clone());
        }
        None
    }
    fn preflight<'a>(
        &'a self,
        target: &'a deskdive::desktop::TargetBinding,
    ) -> BoxFuture<'a, deskdive::desktop::CheckResult> {
        self.io.preflight(target)
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.monitors
            .lock()
            .unwrap()
            .pop()
            .map(StreamExt::boxed)
            .unwrap_or_else(|| self.io.events())
    }
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.io.capabilities();
        caps.keyboard_confirmation = self.keyboard;
        if let Some(source) = self.entry_source {
            caps.intervention.as_mut().unwrap().source = source;
        }
        caps
    }
    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        Box::pin(async {
            Ok(self
                .entry_samples
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    self.entry
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or(TextEntryEvidence::Clear)
                }))
        })
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.requests.lock().unwrap().push(request.clone());
        Box::pin(async move {
            let mut frame = self.io.observe(request).await?;
            if let Some(bounds) = self.bounds_queue.lock().unwrap().pop_front() {
                frame.bounds = bounds;
            }
            frame.monitors = self.display_layout.lock().unwrap().clone();
            if let Some((app, title, editable)) = self.focus {
                let window = frame.active_window.as_mut().unwrap();
                window.app = Some(app.into());
                window.title = title.into();
                window.editable = editable;
            }
            Ok(frame)
        })
    }
    fn apply(
        &self,
        id: u64,
        p: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.io.apply(id, p, token)
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.io.release_all_inputs()
    }
}

impl Desktop {
    async fn start(self: &Arc<Self>, decider: Arc<dyn Decider>) -> ControlHandle {
        self.start_with(config(), decider).await
    }

    async fn start_with(
        self: &Arc<Self>,
        config: ControlConfig,
        decider: Arc<dyn Decider>,
    ) -> ControlHandle {
        let io = &self.io;
        start_control(
            config,
            self.clone(),
            io.clone(),
            None,
            ModelBundle {
                decider,
                speech: io.clone(),
                brain: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap()
    }
}

fn key(name: &str) -> InputKind {
    InputKind::Key {
        key: name.into(),
        pressed: true,
    }
}

fn press(name: &str) -> Update {
    Update::Ready(Action::Key {
        chord: vec![name.into()],
    })
}

async fn submit(control: &ControlHandle, update: Update) -> ResultMsg {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
        .unwrap()
}

async fn review(control: &ControlHandle, update: Update) -> u64 {
    assert!(matches!(
        submit(control, update).await,
        ResultMsg::Nack { .. }
    ));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Reviewing);
    status.review_id.unwrap()
}

fn shift_insert() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Shift".into(), "Insert".into()],
    })
}

fn text_inputs() -> [Update; 6] {
    let paste = |target: &str| Update::SemanticAction {
        intent: "clipboard_paste".into(),
        target: target.into(),
        expected_effect: "inserted".into(),
    };
    [
        Update::Ready(Action::Text("draft".into())),
        press("a"),
        Update::Ready(Action::Key {
            chord: vec!["Meta".into(), "v".into()],
        }),
        shift_insert(),
        paste(""),
        paste("draft"),
    ]
}

#[test]
fn shift_insert_is_protected_entry_for_key_and_hold_on_both_surface_kinds() {
    use deskdive::control::policy::PolicyAction;
    let chord = vec!["sHiFt".into(), "INSERT".into()];
    let hold = HoldSpec {
        inputs: HeldGroup::Keys {
            keys: HeldKeys::One(["Insert".into()]),
            modifier: Some(Modifier::Shift),
        },
        duration_ms: 20.try_into().unwrap(),
    };
    for action in [
        PolicyAction::Native(ResolvedStep::Key {
            chord: chord.clone(),
        }),
        PolicyAction::External(SurfaceGesture::Key { chord }),
        PolicyAction::Hold(hold.clone()),
        PolicyAction::External(SurfaceGesture::Hold(hold)),
    ] {
        assert!(action.requires_entry_check());
    }
    assert!(
        !PolicyAction::Native(ResolvedStep::Key {
            chord: vec!["Insert".into()]
        })
        .requires_entry_check()
    );
}

fn focus_evidence(
    window_id: u32,
    system: Result<Option<i32>, protected::ProtectedEntryReason>,
    app: Result<Option<i32>, protected::ProtectedEntryReason>,
) -> TextEntryEvidence {
    let foreground = || protected::Foreground {
        pid: 12,
        application: "Editor".into(),
        window_id,
        window: 7,
    };
    protected::merge_focus(foreground(), system, app, foreground())
}

fn missing_focus(window_id: u32) -> TextEntryEvidence {
    let missing = protected::ax_attribute(-25212, None);
    focus_evidence(window_id, missing, missing)
}

async fn entry_control(
    entry: TextEntryEvidence,
    cfg: ControlConfig,
) -> (Arc<Harness>, ControlHandle) {
    let desktop = Arc::new(Desktop {
        entry: Mutex::new(Some(entry)),
        entry_source: Some(InterventionSource::QuartzEventTap),
        ..Default::default()
    });
    desktop.io.window.store(42, Ordering::Relaxed);
    let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
    (desktop.io.clone(), control)
}

#[tokio::test]
async fn unknown_focus_blocks_text_printable_keys_and_paste_by_default() {
    let (io, control) = entry_control(missing_focus(42), config()).await;
    for update in text_inputs() {
        let result = submit(&control, update).await;
        assert!(matches!(result, ResultMsg::Failed(_)), "{result:?}");
        assert_eq!(control.status().await.unwrap().review_id, None);
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn guide_and_dry_run_never_actuate_or_offer_unknown_focus_confirmation() {
    for mode in [ExecutionMode::Guide, ExecutionMode::DryRun] {
        let cfg = ControlConfig {
            execution_mode: mode,
            unknown_text_focus: UnknownTextFocus::Confirm,
            ..config()
        };
        let (io, control) = entry_control(missing_focus(42), cfg).await;
        let pointer = Update::Ready(Action::Move {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
        });
        for update in text_inputs().into_iter().chain([press("Escape"), pointer]) {
            let result = submit(&control, update).await;
            assert!(matches!(
                (mode, result),
                (ExecutionMode::Guide, ResultMsg::Failed(_))
                    | (ExecutionMode::DryRun, ResultMsg::Planned { .. })
            ));
            assert_eq!(control.status().await.unwrap().review_id, None);
        }
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn only_dual_ax_no_value_can_offer_a_named_review() {
    use protected::{ax_attribute, check_roles, check_trust};
    let cfg = ControlConfig {
        unknown_text_focus: UnknownTextFocus::Confirm,
        ..config()
    };
    let missing = ax_attribute(-25212, None);
    let secure = Some("AXSecureTextField");
    for other in [
        ax_attribute(-25205, None),
        ax_attribute(-25204, None),
        ax_attribute(0, None),
        ax_attribute(-25212, Some(7)),
        ax_attribute(0, Some(7)),
        Err(check_trust(true, true).unwrap_err()),
        Err(check_trust(false, false).unwrap_err()),
        Err(check_roles(secure, Ok(None)).unwrap_err()),
        Err(check_roles(Some("AXTextField"), Ok(secure)).unwrap_err()),
    ] {
        for evidence in [
            focus_evidence(42, missing, other),
            focus_evidence(42, other, missing),
        ] {
            let (io, control) = entry_control(evidence, cfg.clone()).await;
            let result = submit(&control, press("x")).await;
            assert!(matches!(result, ResultMsg::Failed(_)), "{other:?}");
            assert_eq!(control.status().await.unwrap().review_id, None);
            assert!(io.applied.lock().unwrap().is_empty());
        }
    }
    let (io, control) = entry_control(missing_focus(42), cfg).await;
    review(&control, press("x")).await;
    let details = io.last_review().details;
    assert_eq!(details.application.as_deref(), Some("Editor"));
    assert_eq!(
        details.action,
        deskdive::overlay::ReviewAction::Text { characters: 1 }
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn reviewed_text_rechecks_each_character_and_revokes_on_first_change() {
    use TextEntryEvidence::*;
    let paste = || async {
        protected::before_key_down(
            "V",
            &["Meta".into()],
            &Default::default(),
            &Default::default(),
            || missing_focus(42),
        )
        .await
    };
    for change in [missing_focus(43), Clear, Protected, Unavailable] {
        let mut probes = [missing_focus(42), change, missing_focus(42)].into_iter();
        let mut posted = String::new();
        protected::with_reviewed_focus(missing_focus(42), async {
            let result = protected::type_text(
                "🎵bc",
                || std::future::ready(Ok(probes.next().unwrap())),
                |ch| {
                    posted.push(ch);
                    Ok(())
                },
            )
            .await;
            assert!(result.is_err());
            assert_eq!(posted, "🎵");
            assert_eq!(probes.len(), 1);
            assert!(paste().await.is_err());
        })
        .await;
    }
    protected::with_reviewed_focus(missing_focus(42), async {
        paste().await.unwrap();
    })
    .await;
    assert!(paste().await.is_err());
}

#[tokio::test]
async fn blocked_native_hit_test_yields_to_takeover() {
    let desktop = Arc::new(Desktop {
        hit_started: Some(Default::default()),
        ..Default::default()
    });
    let control = desktop.start(Arc::new(NoopDecider)).await;
    let started = Instant::now();
    let active = control.clone();
    let action = tokio::spawn(async move {
        active
            .submit(
                envelope(&active.status().await.unwrap()),
                Update::Ready(Action::Click {
                    target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                    button: MouseButton::Left,
                    count: 1,
                }),
            )
            .await
    });
    timeout(
        Duration::from_secs(2),
        desktop.hit_started.as_ref().unwrap().notified(),
    )
    .await
    .unwrap();
    desktop.io.physical(key("Escape"));
    let status = timeout(Duration::from_millis(100), control.status())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, SessionState::Paused);
    assert!(started.elapsed() < Duration::from_millis(300));
    let _ = action.await.unwrap();
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn protected_entry_does_not_publish_proposal_or_admission_capture() {
    let desktop = Arc::new(Desktop {
        entry: Mutex::new(Some(TextEntryEvidence::Protected)),
        ..Default::default()
    });
    let mut cfg = config();
    cfg.session_events.enabled = true;
    let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
    let reader = control.session_events().await.unwrap();
    assert!(
        matches!(submit(&control,shift_insert()).await,ResultMsg::Failed(s) if s=="protected_entry")
    );
    assert!(desktop.io.captures.load(Ordering::Relaxed) > 0);
    assert!(!reader.read_after(0).iter().any(|event| matches!(
        event.fact,
        SessionFact::ActionProposed { .. } | SessionFact::ObservationPublished { .. }
    )));
}

#[tokio::test]
async fn protected_confirmation_erases_canonical_payload_but_retires_id() {
    use deskdive::host::{
        ActRequest, ExternalAction, ExternalReply, ExternalRequest as R, RequestId, RequestState,
        SubmissionOutcome,
    };
    let desktop = Arc::new(Desktop::default());
    let control = desktop
        .start_with(
            ControlConfig {
                execution_mode: ExecutionMode::StepConfirm,
                ..config()
            },
            Arc::new(NoopDecider),
        )
        .await;
    let local = LocalHost::new(control.clone());
    let host = local.external().unwrap();
    let ExternalReply::Registered(caps) = host.request(R::RegisterClient).await.unwrap() else {
        panic!()
    };
    let client = caps.client_scope;
    let ExternalReply::Image { viewport, .. } = host
        .request(R::Observe {
            client,
            include_image: true,
            monitor_id: None,
            roi: None,
            max_size: None,
            since_observation_id: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let request_id = RequestId(1);
    let act = |text: &str| R::Act {
        client,
        request_id,
        action: ActRequest {
            observation: viewport.source,
            coordinates: Default::default(),
            options: Default::default(),
            action: ExternalAction::Update(Update::Ready(Action::Text(text.into()))),
        },
    };
    let ExternalReply::Result(RequestState::Submitted(submitted)) =
        host.request(act("private")).await.unwrap()
    else {
        panic!()
    };
    let SubmissionOutcome::Reviewing(review) = submitted.outcome else {
        panic!()
    };
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Protected);
    let mut outcomes = control.review_outcomes();
    desktop.io.confirm(review.0);
    let _ = timeout(Duration::from_secs(2), outcomes.recv())
        .await
        .unwrap()
        .unwrap();
    for request in [
        R::GetResult { client, request_id },
        act("private"),
        act("other"),
    ] {
        assert_eq!(
            host.request(request).await.unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::ResultUnavailable))
        );
    }
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn positive_protection_survives_unavailable_entry_evidence_for_the_same_window() {
    for source in [
        InterventionSource::Win32LowLevelHook,
        #[cfg(target_os = "linux")]
        InterventionSource::XInput2,
    ] {
        let desktop = Arc::new(Desktop {
            entry: Mutex::new(Some(TextEntryEvidence::Protected)),
            entry_source: Some(source),
            ..Default::default()
        });
        desktop.io.window.store(42, Ordering::Relaxed);
        let control = desktop.start(Arc::new(NoopDecider)).await;
        assert_eq!(
            submit(&control, shift_insert()).await.wire_payload(),
            serde_json::json!({"status":"failed", "reason":"protected_entry"})
        );

        // Unavailable is the adapter's result when its protection probe times out.
        *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Unavailable);
        control.observe(Default::default()).await.unwrap();
        for update in text_inputs() {
            assert!(matches!(submit(&control, update).await,
                ResultMsg::Failed(reason) if reason == "protected_entry"));
            assert_eq!(control.status().await.unwrap().review_id, None);
        }
        assert!(desktop.io.applied.lock().unwrap().is_empty());

        // Ordinary optional evidence is still sufficient for a different window.
        desktop.io.window.store(43, Ordering::Relaxed);
        control.observe(Default::default()).await.unwrap();
        assert!(matches!(
            submit(&control, shift_insert()).await,
            ResultMsg::Executed { .. }
        ));
        desktop.io.window.store(42, Ordering::Relaxed);
        control.observe(Default::default()).await.unwrap();
        assert!(matches!(submit(&control, shift_insert()).await,
            ResultMsg::Failed(reason) if reason == "protected_entry"));
        *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Clear);
        assert!(matches!(
            submit(&control, shift_insert()).await,
            ResultMsg::Executed { .. }
        ));
        assert_eq!(desktop.io.applied.lock().unwrap().len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn equal_unavailable_entry_samples_respect_the_effective_review_policy() {
    for strict in [false, true] {
        let desktop = Arc::new(Desktop {
            entry: Mutex::new(Some(TextEntryEvidence::Unavailable)),
            entry_source: Some(InterventionSource::Win32LowLevelHook),
            ..Default::default()
        });
        let mut cfg = ControlConfig {
            execution_mode: ExecutionMode::StepConfirm,
            ..config()
        };
        cfg.policy.require_verified_non_protected_entry = strict;
        let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
        if strict {
            assert!(matches!(submit(&control, shift_insert()).await,
                ResultMsg::Failed(reason) if reason == "entry_evidence_required"));
            assert_eq!(control.status().await.unwrap().review_id, None);
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        } else {
            let id = review(&control, shift_insert()).await;
            let mut outcomes = control.review_outcomes();
            desktop.io.confirm(id);
            let (approved, outcome) = timeout(Duration::from_secs(1), outcomes.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(approved, id);
            assert!(
                matches!(outcome, Ok(ResultMsg::Executed { .. })),
                "{outcome:?}"
            );
            assert_eq!(desktop.io.applied.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn protection_discovered_while_reviewing_survives_return_to_the_original_sample() {
    let desktop = Arc::new(Desktop {
        entry: Mutex::new(Some(TextEntryEvidence::Unavailable)),
        entry_source: Some(InterventionSource::Win32LowLevelHook),
        ..Default::default()
    });
    let control = desktop
        .start_with(
            ControlConfig {
                execution_mode: ExecutionMode::StepConfirm,
                ..config()
            },
            Arc::new(NoopDecider),
        )
        .await;
    let id = review(&control, shift_insert()).await;
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Protected);
    timeout(Duration::from_secs(1), async {
        loop {
            let status = control.status().await.unwrap();
            if status.state == SessionState::Paused {
                assert_eq!(
                    status.pause_cause,
                    Some(PauseCause::Review(ReviewRejection::EntryBlocked))
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Unavailable);
    desktop.io.confirm(id);
    assert_eq!(control.status().await.unwrap().review_id, None);
    control.resume().await.unwrap();
    assert!(matches!(submit(&control, shift_insert()).await,
        ResultMsg::Failed(reason) if reason == "protected_entry"));
    assert_eq!(control.status().await.unwrap().review_id, None);
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn strict_review_requires_clear_entry_at_both_post_acceptance_checks() {
    use TextEntryEvidence::{Clear, Unavailable};
    for samples in [
        vec![Unavailable],
        vec![Clear, Unavailable],
        vec![Clear, Clear],
    ] {
        let desktop = Arc::new(Desktop {
            entry: Mutex::new(Some(Clear)),
            entry_source: Some(InterventionSource::Win32LowLevelHook),
            ..Default::default()
        });
        let mut cfg = ControlConfig {
            execution_mode: ExecutionMode::StepConfirm,
            ..config()
        };
        cfg.policy.require_verified_non_protected_entry = true;
        let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
        let id = review(&control, shift_insert()).await;
        let allowed = samples.iter().all(|sample| *sample == Clear);
        desktop.entry_samples.lock().unwrap().extend(samples);
        let mut outcomes = control.review_outcomes();
        desktop.io.confirm(id);
        let (approved, outcome) = timeout(Duration::from_secs(1), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(approved, id);
        assert!(desktop.entry_samples.lock().unwrap().is_empty());
        if allowed {
            assert!(matches!(outcome, Ok(ResultMsg::Executed { .. })));
        } else {
            assert!(
                matches!(outcome, Ok(ResultMsg::Failed(reason)) if reason == ERR_DRIFT_CANCELLED)
            );
            assert_eq!(
                control.status().await.unwrap().pause_cause,
                Some(PauseCause::Review(ReviewRejection::EntryBlocked))
            );
        }
        assert_eq!(
            desktop.io.applied.lock().unwrap().len(),
            usize::from(allowed)
        );
    }
}

#[tokio::test]
async fn strict_policy_blocks_confirmable_ax_unknown_focus() {
    let mut cfg = ControlConfig {
        unknown_text_focus: UnknownTextFocus::Confirm,
        ..config()
    };
    cfg.policy.require_verified_non_protected_entry = true;
    let (io, control) = entry_control(missing_focus(42), cfg).await;
    for update in text_inputs() {
        assert!(matches!(submit(&control, update).await,
            ResultMsg::Failed(reason) if reason == "entry_evidence_required"));
    }
    assert_eq!(control.status().await.unwrap().review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn missing_trusted_confirmation_is_an_immediate_typed_refusal() {
    for mode in [ExecutionMode::Standard, ExecutionMode::StepConfirm] {
        let io = Arc::new(Harness::default());
        let mut cfg = ControlConfig {
            execution_mode: mode,
            ..config()
        };
        cfg.session_events.enabled = true;
        let control = io
            .start_with_overlay(cfg, Arc::new(NoopOverlay::new()))
            .await;
        let status = control.status().await.unwrap();
        assert!(!status.supervision.unwrap().confirmation_available);
        let update = press(if mode == ExecutionMode::Standard {
            "Delete"
        } else {
            "Tab"
        });
        let result = timeout(
            Duration::from_millis(50),
            control.submit_with_owner(
                GrantOwner::Mcp,
                envelope(&control.status().await.unwrap()),
                update,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let wire = result.wire_payload();
        assert_eq!(wire["code"], "confirmation_unavailable");
        assert_eq!(wire["review_required"], true);
        assert_eq!(wire["executed"], false);
        assert_eq!(wire["retryable"], false);
        let status = control.status().await.unwrap();
        assert_eq!(
            (status.state, status.review_id, status.grant_owner),
            (SessionState::Ready, None, None)
        );
        assert!(io.applied.lock().unwrap().is_empty());
        assert!(
            control
                .session_events()
                .await
                .unwrap()
                .read_after(0)
                .iter()
                .any(|event| matches!(
                    event.fact, SessionFact::ActuationSettled {
                        dispatch: DispatchDisposition::NotDispatched,
                        reason: Some(RefusalCode::ConfirmationUnavailable), held_inputs, ..
                    } if held_inputs == (&HeldInputs::default()).into()
                ))
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn external_policy_required_review_without_trusted_overlay_returns_confirmation_unavailable()
{
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.policy.external = Some(deskdive::config::ExternalPolicy {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            "IFS= read -r request || exit 1; printf '%s\\n' '{\"verdict\":\"require_review\"}'"
                .into(),
        ],
    });
    cfg.session_events.enabled = true;
    let control = io
        .start_with_overlay(cfg, Arc::new(NoopOverlay::new()))
        .await;
    let result = timeout(Duration::from_secs(1), submit(&control, press("Tab")))
        .await
        .unwrap();
    assert_eq!(
        result.wire_payload()["code"],
        "confirmation_unavailable",
        "{result:?}"
    );
    assert_eq!(control.status().await.unwrap().review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(
        control
            .session_events()
            .await
            .unwrap()
            .read_after(0)
            .iter()
            .any(|event| matches!(
                event.fact,
                SessionFact::PolicyEvaluated {
                    decision: PolicyDecision::RequireReview {
                        source: deskdive::control::policy::ReviewSource::ExternalEvaluator,
                        reason: deskdive::control::policy::ReviewReason::EvaluatorRequested,
                    },
                    ..
                }
            ))
    );
}

#[tokio::test]
async fn popup_detected_at_the_dispatch_preflight_never_reaches_the_actuator() {
    let io = Arc::new(Harness::default());
    io.preflight.lock().unwrap().push_back(CheckResult::Changed);
    let mut cfg = config();
    cfg.session_events.enabled = true;
    let control = io.start_with_config(cfg).await;
    let point = NormPoint { x: 0.5, y: 0.5 };
    assert!(matches!(submit(&control, Update::Ready(Action::Click {
        target: Target::Point(point), button: MouseButton::Left, count: 1,
    })).await, ResultMsg::Failed(reason) if reason == "stale_target"));
    assert_eq!(
        *io.probes.lock().unwrap(),
        [Some(
            point
                .to_pixel(Rect {
                    x: -20,
                    y: 10,
                    width: 640,
                    height: 480,
                })
                .unwrap()
        )]
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());
    assert!(control.session_events().await.unwrap().read_after(0).iter().any(|event| matches!(
        event.fact, SessionFact::ActuationSettled { dispatch: DispatchDisposition::NotDispatched,
            reason: Some(RefusalCode::StaleTarget), evidence, held_inputs, .. }
        if evidence.dispatched_against.is_none() && held_inputs == (&HeldInputs::default()).into()
    )));
}

async fn stall(
    io: &Harness,
    control: &ControlHandle,
) -> tokio::task::JoinHandle<Result<ResultMsg, ControlError>> {
    let owner = control.clone();
    let header = envelope(&control.status().await.unwrap());
    let job = tokio::spawn(async move {
        owner
            .submit(header, Update::Ready(Action::Text("slow".into())))
            .await
    });
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    job
}

#[tokio::test(start_paused = true)]
async fn escape_cancels_active_and_queued_steps_and_stops_through_350_ms() {
    for (gap, state) in [(350, SessionState::Terminated), (351, SessionState::Paused)] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let active = stall(&io, &control).await;
        let header = envelope(&control.status().await.unwrap());
        let owner = control.clone();
        let queued = tokio::spawn(async move { owner.submit(header, press("a")).await });
        tokio::task::yield_now().await;
        io.physical(key("Escape"));
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        assert!(matches!(
            active.await.unwrap(),
            Err(ControlError::Blocked(SessionState::Paused))
        ));
        assert!(matches!(queued.await.unwrap(), Ok(ResultMsg::Nack { .. })));
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        tokio::time::advance(Duration::from_millis(gap)).await;
        io.physical(key("Escape"));
        assert_eq!(control.status().await.unwrap().state, state);
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn double_escape_uses_server_intervals_even_when_delivery_is_batched() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let escape = |ms| {
        io.input.push(InputEvent {
            source: InputSource::Physical,
            at: Instant::now(),
            server_time_ms: Some(ms),
            kind: key("Escape"),
        })
    };
    escape(u32::MAX - 451);
    escape(u32::MAX - 100);
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    escape(249);
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test]
async fn monitor_eof_and_errors_lock_idle_and_active_sessions_until_physical_recovery() {
    for active in [true, false] {
        for error in [true, false] {
            let desktop = Arc::new(Desktop::default());
            let (tx, rx) = mpsc::unbounded();
            desktop.monitors.lock().unwrap().push(rx);
            let control = desktop.start(Arc::new(NoopDecider)).await;
            let job = if active {
                Some(stall(&desktop.io, &control).await)
            } else {
                None
            };
            if error {
                tx.unbounded_send(Err(DesktopError::Backend("device lost".into())))
                    .unwrap();
            }
            drop(tx);
            assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
            if let Some(job) = job {
                assert!(job.await.unwrap().is_err());
                assert!(desktop.io.tokens.lock().unwrap()[0].is_cancelled());
            }
            assert!(
                matches!(control.resume().await,Err(ControlError::Desktop(DesktopError::Unavailable(s))) if s.contains("monitor"))
            );
            assert!(control.begin_edit().await.is_err());
            control.reconnect_monitor().await.unwrap();
            desktop.io.input.push(InputEvent {
                server_time_ms: None,
                at: Instant::now(),
                source: InputSource::Synthetic,
                kind: key("a"),
            });
            assert!(control.resume().await.is_err());
            desktop.io.physical(key("a"));
            control.resume().await.unwrap();
            assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn only_a_matching_hud_click_or_exclusively_consumed_physical_chord_can_confirm() {
    for keyboard in [false, true] {
        let desktop = Arc::new(Desktop {
            keyboard,
            ..Default::default()
        });
        let control = desktop.start(Arc::new(NoopDecider)).await;
        let io = &desktop.io;
        let id = review(&control, press("Delete")).await;
        let mut results = control.review_outcomes();
        io.confirm(id + 1);
        assert!(results.recv().await.unwrap().1.is_err());
        for name in ["Ctrl", "Enter"] {
            io.input.push(InputEvent {
                server_time_ms: None,
                at: Instant::now(),
                source: InputSource::Synthetic,
                kind: key(name),
            });
        }
        assert!(control.resume().await.is_err());
        assert_eq!(control.status().await.unwrap().review_id, Some(id));
        assert!(io.applied.lock().unwrap().is_empty());
        io.physical(key("Ctrl"));
        io.physical(key("Enter"));
        if !keyboard {
            assert_eq!(control.status().await.unwrap().review_id, Some(id));
            assert!(io.applied.lock().unwrap().is_empty());
            io.confirm(id);
        }
        let (approved, result) = timeout(Duration::from_secs(2), results.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(approved, id);
        assert!(matches!(result, Ok(ResultMsg::Executed { .. })));
        assert_eq!(io.applied.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn backspace_requires_positive_focused_control_evidence_and_no_modifier() {
    for (app, title, editable) in [
        ("Firefox", "Text Editor", None),
        ("Editor", "Draft", None),
        ("Notepad", "另存为", Some(false)),
        ("Editor", "Save As", Some(true)),
        ("Firefox", "Form", Some(true)),
    ] {
        let desktop = Arc::new(Desktop {
            focus: Some((app, title, editable)),
            ..Default::default()
        });
        let control = desktop.start(Arc::new(NoopDecider)).await;
        if editable != Some(true) {
            review(&control, press("Backspace")).await;
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        } else {
            assert!(matches!(
                submit(&control, press("Backspace")).await,
                ResultMsg::Executed { .. }
            ));
            review(
                &control,
                Update::Ready(Action::Key {
                    chord: vec!["Ctrl".into(), "Backspace".into()],
                }),
            )
            .await;
            assert_eq!(desktop.io.applied.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn raw_backspace_is_a_named_key_and_multilingual_floors_survive_disabled_decisions() {
    for update in [
        press("\x08"),
        Update::Ready(Action::Text("\x08".into())),
        Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "\x08".into()],
        }),
    ] {
        let desktop = Arc::new(Desktop {
            focus: Some(("Browser", "Canvas", Some(false))),
            ..Default::default()
        });
        let control = desktop.start(Arc::new(NoopDecider)).await;
        let id = review(&control, update).await;
        let mut outcomes = control.review_outcomes();
        desktop.io.confirm(id);
        outcomes.recv().await.unwrap().1.unwrap();
        assert!(
            matches!(&desktop.io.applied.lock().unwrap().last().unwrap().1,
            Primitive::Key { chord } if chord.last().unwrap() == "Backspace")
        );
    }
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(NoopDecider)).await;
    for label in [
        "永久删除文件",
        "发送邮件",
        "确认付款",
        "去支付",
        "清空回收站",
        "转账",
        "提交",
        "覆盖",
        "削除",
        "送信",
        "Supprimer",
        "Löschen",
        "Eliminar",
    ] {
        let id = review(
            &control,
            Update::Ready(Action::Click {
                target: Target::Query(label.into()),
                button: MouseButton::Left,
                count: 1,
            }),
        )
        .await;
        control.cancel_review(id).await.unwrap();
        control.resume().await.unwrap();
    }
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

struct Escalate;
impl Decider for Escalate {
    fn risk_escalation(&self, _: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
        assert!(matches!(input.update, Update::Ready(Action::Click { .. })));
        assert_eq!(input.frame.unwrap().get_pixel(31, 23).0[1], 155);
        Box::pin(async { Ok(RiskEscalation::Review) })
    }
    fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
        unreachable!()
    }
    fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
        unreachable!()
    }
    fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
        unreachable!()
    }
}

#[tokio::test]
async fn mandatory_classes_survive_allow_and_coordinate_clicks_can_escalate() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for intent in [
        "FileDelete",
        "ExternalSend",
        "TerminalExec",
        "Purchase",
        "terminal_exec",
    ] {
        let id = review(
            &control,
            Update::SemanticAction {
                intent: intent.into(),
                target: "item".into(),
                expected_effect: "done".into(),
            },
        )
        .await;
        control.cancel_review(id).await.unwrap();
        control.resume().await.unwrap();
    }
    review(
        &control,
        Update::Ready(Action::Key {
            chord: vec!["Alt".into(), "F4".into()],
        }),
    )
    .await;
    assert!(io.applied.lock().unwrap().is_empty());
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(Escalate)).await;
    control.observe(CaptureRequest::default()).await.unwrap();
    desktop.io.pixel.store(155, Ordering::Relaxed);
    review(
        &control,
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        }),
    )
    .await;
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    assert!(desktop.io.goals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn russian_commands_chatter_and_destructive_labels_use_unicode_words() {
    use AddressabilityVerdict::{Command, Ignore, Uncertain};
    let ctx = Ctx {
        budget: None,
        execution_mode: ExecutionMode::Standard,
        command_origin: None,
        memory: Default::default(),
        session_id: "ru".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: CancellationToken::new(),
    };
    let local = LocalDecider::default();
    let classify = |text: &str| local.addressability(ctx.clone(), text.into());
    for word in ["Привет!", "СПАСИБО", "хорошо", "ладно", "угу"] {
        assert_eq!(classify(word).await.unwrap(), Ignore);
    }
    for verb in [
        "нажми",
        "кликни",
        "открой",
        "закрой",
        "введи",
        "напечатай",
        "прокрути",
        "переключи",
        "сохрани",
        "удали",
        "стоп",
        "отмени",
        "скопируй",
        "вставь",
        "перетащи",
    ] {
        let phrase = format!("Пожалуйста, {} файл.", verb.to_uppercase());
        assert_eq!(classify(&phrase).await.unwrap(), Command, "{phrase}");
    }
    assert_eq!(
        classify("Можешь, пожалуйста, нажми сюда").await.unwrap(),
        Command
    );
    assert_eq!(classify("стопка").await.unwrap(), Uncertain);

    // The disabled route allows everything. The mandatory gate still applies.
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(NoopDecider)).await;
    for label in [
        "удалить",
        "отправить",
        "оплатить",
        "очистить",
        "купить",
        "подтвердить",
        "разрешить",
        "перевести",
        "опубликовать",
        "перезаписать",
    ] {
        let update = support::query_click(&format!("«{}»", label.to_uppercase()));
        let input = RiskInput {
            update: update.clone(),
            frame: None,
        };
        assert_eq!(
            local.risk_escalation(ctx.clone(), input).await.unwrap(),
            RiskEscalation::Review,
            "{label}"
        );
        let id = review(&control, update).await;
        control.cancel_review(id).await.unwrap();
        control.resume().await.unwrap();
    }
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_and_confirmation_ignore_cached_pixels_and_mcp_capture_options() {
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(NoopDecider)).await;
    let mcp = CaptureRequest {
        monitor_id: Some("remote".into()),
        max_size: None,
    };
    control.observe(mcp.clone()).await.unwrap();
    desktop.io.pixel.store(200, Ordering::Relaxed);
    let id = review(&control, press("Delete")).await;
    let mut results = control.review_outcomes();
    desktop.io.confirm(id);
    assert!(matches!(
        results.recv().await.unwrap().1,
        Ok(ResultMsg::Executed { .. })
    ));
    assert_eq!(
        *desktop.requests.lock().unwrap(),
        [mcp, config().capture, config().capture, config().capture]
    );
    assert_eq!(desktop.io.applied.lock().unwrap()[0].0, 4);
}

#[tokio::test]
async fn invalid_steps_and_zero_timeout_are_rejected_before_desktop_work() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for step in [
        ActionBlockStep::Scroll {
            target: Target::Query("list".into()),
            delta: 21,
        },
        ActionBlockStep::PressKey {
            chord: vec![" ".into()],
        },
        ActionBlockStep::Move {
            target: Target::Point(NormPoint { x: f64::NAN, y: 0. }),
        },
    ] {
        assert!(ActionBlock::new(vec![step.clone()]).is_err());
        assert!(matches!(
            control
                .submit(
                    envelope(&control.status().await.unwrap()),
                    Update::Ready(step.into())
                )
                .await,
            Err(ControlError::InvalidRequest(_))
        ));
    }
    assert!(ActionBlock::new(vec![ActionBlockStep::Wait { ms: 1 }; 4]).is_err());
    assert!(ControlValidation::model_timeout_secs(Some(0)).is_err());
    let invalid = ControlConfig {
        model_timeout: Duration::ZERO,
        ..config()
    };
    assert!(
        matches!(start_control(invalid,io.clone(),io.clone(),None,ModelBundle {
        decider: Arc::new(NoopDecider), speech:io.clone(), brain:io.clone(), motor:io.clone(), verify:io.clone(), capabilities:io.capabilities,
    }).await, Err(ControlError::InvalidRequest(reason)) if reason.contains("model_timeout_secs"))
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn unverified_and_stale_clicks_preserve_the_prompt_and_allow_an_immediate_answer() {
    use deskdive::overlay::ReviewActivation;

    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let mut results = control.review_outcomes();
    // A previous session can reuse the same review number on this desktop.
    let earlier = Arc::new(Harness::default());
    let old_control = earlier.start().await;
    let old_id = review(&old_control, press("Delete")).await;
    let mut previous = earlier.last_review().presentation_id;
    old_control.stop().await.unwrap();
    for cancel in [false, true] {
        let id = review(&control, press("Delete")).await;
        let prompt = io.last_review();
        if !cancel {
            assert_eq!(id, old_id);
        }
        assert!(prompt.presentation_id > previous);
        for (presentation_id, verified_origin) in
            [(prompt.presentation_id, false), (previous, true)]
        {
            io.hud.push(OverlayEvent::ConfirmClicked(ReviewActivation {
                review_id: id,
                presentation_id,
                verified_origin,
            }));
            assert_eq!(control.status().await.unwrap().review_id, Some(id));
            assert_eq!(io.last_review(), prompt);
            assert!(results.try_recv().is_err());
        }
        previous = prompt.presentation_id;
        io.input.push(InputEvent {
            server_time_ms: None,
            at: Instant::now(),
            source: InputSource::Synthetic,
            kind: InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: true,
            },
        });
        if cancel {
            io.hud.push(OverlayEvent::CancelClicked(id));
            assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        } else {
            io.confirm(id);
            assert!(matches!(
                timeout(Duration::from_secs(2), results.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .1,
                Ok(ResultMsg::Executed { .. })
            ));
        }
        assert_eq!(io.applied.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn dialog_and_super_actions_require_review() {
    let desktop = Arc::new(Desktop {
        focus: Some(("#32770", "Save As", Some(false))),
        ..Default::default()
    });
    let control = desktop.start(Arc::new(NoopDecider)).await;
    for update in [
        press("Backspace"),
        Update::Ready(Action::Key {
            chord: vec!["Super".into(), "q".into()],
        }),
        Update::Ready(Action::Text("ls\n".into())),
        Update::SemanticAction {
            intent: "clipboard_paste".into(),
            target: "rm -rf\r".into(),
            expected_effect: "paste".into(),
        },
    ] {
        let rid = review(&control, update).await;
        control.cancel_review(rid).await.unwrap();
        control.resume().await.unwrap();
    }
}

struct EscalateAny;
impl Decider for EscalateAny {
    fn risk_escalation(&self, _: Ctx, _: RiskInput) -> Decision<RiskEscalation> {
        Box::pin(async { Ok(RiskEscalation::Review) })
    }
    fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
        unreachable!()
    }
    fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
        unreachable!()
    }
    fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
        unreachable!()
    }
}

#[tokio::test]
async fn display_gap_blocks_review_before_confirm_and_after_layout_change() {
    let desktop = Arc::new(Desktop::default());
    let monitor = |x, height| MonitorInfo {
        id: format!("display-{x}"),
        bounds: Rect {
            x,
            y: 10,
            width: 320,
            height,
        },
        scale_factor: 1.,
        primary: x == -20,
        work_area: None,
    };
    *desktop.display_layout.lock().unwrap() = vec![monitor(-20, 480), monitor(300, 240)];
    let control = desktop.start(Arc::new(EscalateAny)).await;
    let click = Update::Ready(Action::Click {
        target: Target::Point(NormPoint { x: 0.75, y: 0.75 }),
        button: MouseButton::Left,
        count: 1,
    });
    let result = control
        .submit(envelope(&control.status().await.unwrap()), click.clone())
        .await;
    assert!(matches!(
        result, Err(ControlError::InvalidRequest(reason)) if reason == "Target outside captured display"
    ));
    assert!(control.status().await.unwrap().review_id.is_none());
    assert!(
        !desktop
            .io
            .scenes
            .lock()
            .unwrap()
            .iter()
            .any(|scene| matches!(scene.pill, PillState::Reviewing(_)))
    );
    control.resume().await.unwrap();

    desktop.display_layout.lock().unwrap()[1].bounds.height = 480;
    let id = review(&control, click).await;
    let mut results = control.review_outcomes();
    desktop.display_layout.lock().unwrap()[1].bounds.height = 240;
    desktop.io.confirm(id);
    let (_, outcome) = timeout(Duration::from_secs(2), results.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, Ok(ResultMsg::Failed(reason)) if reason == ERR_DRIFT_CANCELLED));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn display_bounds_change_remaps_or_blocks_reviewed_points() {
    let wide = Rect {
        x: 0,
        y: 0,
        width: 400,
        height: 100,
    };
    let narrow = Rect {
        x: 0,
        y: 0,
        width: 200,
        height: 100,
    };
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(EscalateAny)).await;
    let click = |x| {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        })
    };

    // The client and risk assessment saw a wide screen. The target is
    // already gone on the capture used to draw the review.
    desktop
        .bounds_queue
        .lock()
        .unwrap()
        .extend([wide, wide, narrow]);
    control.observe(CaptureRequest::default()).await.unwrap();
    let result = control
        .submit(envelope(&control.status().await.unwrap()), click(0.75))
        .await;
    assert!(matches!(
        result, Err(ControlError::InvalidRequest(reason)) if reason == "Target outside captured display"
    ));
    assert!(control.status().await.unwrap().review_id.is_none());
    assert!(
        !desktop
            .io
            .scenes
            .lock()
            .unwrap()
            .iter()
            .any(|scene| { matches!(scene.pill, PillState::Reviewing(_)) })
    );
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    control.resume().await.unwrap();

    // A second shrink happens after a valid review was drawn.
    desktop
        .bounds_queue
        .lock()
        .unwrap()
        .extend([wide, wide, wide, narrow]);

    control.observe(CaptureRequest::default()).await.unwrap();
    let mut results = control.review_outcomes();
    let id = review(&control, click(0.75)).await;
    desktop.io.confirm(id);
    let (_, outcome) = timeout(Duration::from_secs(2), results.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, Ok(ResultMsg::Failed(reason)) if reason == ERR_DRIFT_CANCELLED));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    control.resume().await.unwrap();

    // This point is still on screen and keeps its original pixel position.
    desktop
        .bounds_queue
        .lock()
        .unwrap()
        .extend([wide, wide, narrow, narrow, narrow]);
    control.observe(CaptureRequest::default()).await.unwrap();
    let id = review(&control, click(0.25)).await;
    desktop.io.confirm(id);
    let (_, outcome) = timeout(Duration::from_secs(2), results.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, Ok(ResultMsg::Verified(_))), "{outcome:?}");
    match desktop.io.applied.lock().unwrap()[0].1 {
        Primitive::Click { point, .. } => {
            assert!((point.x - (100.0 / 199.0)).abs() < 0.01, "{}", point.x);
        }
        ref other => panic!("unexpected primitive: {other:?}"),
    }
}

#[tokio::test]
async fn hud_resume_reconnects_failed_monitor_and_allows_physical_resume() {
    let desktop = Arc::new(Desktop::default());
    let (tx1, rx1) = mpsc::unbounded();
    let (tx2, rx2) = mpsc::unbounded();
    desktop.monitors.lock().unwrap().extend([rx2, rx1]);
    let control = desktop.start(Arc::new(NoopDecider)).await;
    drop(tx1);
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    desktop.io.hud.push(OverlayEvent::ResumeClicked);
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(control.resume().await.is_err());
    tx2.unbounded_send(Ok(InputEvent {
        server_time_ms: None,
        at: Instant::now(),
        source: InputSource::Physical,
        kind: key("a"),
    }))
    .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            desktop.io.hud.push(OverlayEvent::ResumeClicked);
            if control.status().await.unwrap().state == SessionState::Ready {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn guide_and_step_confirm_cannot_be_downgraded_and_keep_read_only_actions() {
    for mode in [ExecutionMode::Guide, ExecutionMode::StepConfirm] {
        let mut cfg = config();
        cfg.restrict_execution_mode(mode);
        cfg.restrict_execution_mode(ExecutionMode::Standard);
        let io = Arc::new(Harness::default());
        let handle = io.start_with_config(cfg).await;
        for action in [
            Action::Clear,
            Action::Inspect { target: None },
            Action::Wait(Duration::from_millis(1)),
        ] {
            let result = submit(&handle, Update::Ready(action)).await;
            assert!(!matches!(
                result,
                ResultMsg::Nack { .. } | ResultMsg::Failed(_)
            ));
        }
        for update in [
            support::query_click("folder"),
            press("a"),
            Update::Ready(Action::Text("draft".into())),
            Update::SemanticAction {
                intent: "launch_app".into(),
                target: "never-launch".into(),
                expected_effect: "opened".into(),
            },
        ] {
            if mode == ExecutionMode::Guide {
                assert!(matches!(
                    submit(&handle, update).await,
                    ResultMsg::Failed(_)
                ));
                assert!(io.goals.lock().unwrap().is_empty());
            } else {
                let id = review(&handle, update).await;
                assert_eq!(io.last_review().review_id, id);
                handle.cancel_review(id).await.unwrap();
                handle.resume().await.unwrap();
            }
            assert!(io.applied.lock().unwrap().is_empty());
        }
    }
}

enum RiskProbe {
    Offline,
    Slow,
}
impl Decider for RiskProbe {
    fn risk_escalation(&self, ctx: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
        assert!(matches!(input.update, Update::Ready(Action::Click { .. })));
        assert!(
            (Duration::from_secs(2)..=Duration::from_secs(3))
                .contains(&(ctx.deadline - Instant::now()))
        );
        match self {
            Self::Offline => {
                Box::pin(async { Err(ModelError::Transport("connection reset".into())) })
            }
            Self::Slow => Box::pin(std::future::pending()),
        }
    }
    fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
        unreachable!()
    }
    fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
        unreachable!()
    }
    fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn risk_advice_requires_review_on_transport_loss_and_timeout() {
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(RiskProbe::Offline)).await;
    let id = review(&control, support::query_click("File")).await;
    control.cancel_review(id).await.unwrap();
    control.resume().await.unwrap();
    review(&control, press("Delete")).await;
    assert!(desktop.io.applied.lock().unwrap().is_empty());

    let desktop = Arc::new(Desktop::default());
    let control = desktop.start(Arc::new(RiskProbe::Slow)).await;
    let start = Instant::now();
    review(&control, support::query_click("File")).await;
    assert!(start.elapsed() <= Duration::from_secs(3));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn selected_monitor_survives_risk_capture_preview_and_confirmation() {
    let desktop = Arc::new(Desktop::default());
    let monitor = |x| MonitorInfo {
        id: format!("screen-{x}"),
        bounds: Rect {
            x,
            y: 10,
            width: 640,
            height: 480,
        },
        scale_factor: 1.,
        primary: x != -20,
        work_area: None,
    };
    *desktop.display_layout.lock().unwrap() = vec![monitor(-20), monitor(620)];
    let control = desktop.start(Arc::new(Escalate)).await;
    let selected = CaptureRequest {
        monitor_id: Some("screen--20".into()),
        max_size: None,
    };
    let client = CaptureRequest {
        max_size: Some((20, 20)),
        ..selected.clone()
    };
    control.observe(client.clone()).await.unwrap();
    desktop.io.pixel.store(155, Ordering::Relaxed);
    let id = review(
        &control,
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        }),
    )
    .await;
    let mut results = control.review_outcomes();
    desktop.io.confirm(id);
    assert!(matches!(
        results.recv().await.unwrap().1,
        Ok(ResultMsg::Verified(_))
    ));
    let requests = desktop.requests.lock().unwrap();
    assert_eq!(requests[0], client);
    assert_eq!(requests.len(), 6);
    assert!(requests[1..].iter().all(|r| *r == selected));
}

#[tokio::test]
async fn candidate_selection_is_bound_to_the_observation_and_preserves_ambiguity() {
    let first = NormPoint { x: 0.1, y: 0.5 };
    let second = NormPoint { x: 0.9, y: 0.5 };
    for (label, id, selected) in [("File", 1, true), ("Save", 1, false), ("File", 2, false)] {
        let desktop = Arc::new(Desktop::default());
        let candidate = |s: &str, point| GroundingCandidate {
            label: s.into(),
            point,
            bounds: None,
        };
        *desktop.io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Candidates {
            observation_id: id,
            candidates: vec![candidate(label, first), candidate("Save", second)],
        }]);
        let control = desktop.start(Arc::new(LocalDecider::default())).await;
        let update = support::query_click("Save");
        let result = control
            .submit(envelope(&control.status().await.unwrap()), update)
            .await;
        if selected {
            assert!(matches!(result, Ok(ResultMsg::Verified(_))));
            assert!(
                matches!(desktop.io.applied.lock().unwrap()[0].1, Primitive::Click { point, .. } if point == second)
            );
        } else {
            assert!(matches!(
                result,
                Err(ControlError::Model(ModelError::Protocol(_))) | Ok(ResultMsg::Nack { .. })
            ));
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn localized_title_does_not_hide_an_already_focused_application() {
    let desktop = Arc::new(Desktop {
        focus: Some(("Editor", "未命名文档", None)),
        ..Default::default()
    });
    let control = desktop.start(Arc::new(NoopDecider)).await;
    let result = submit(
        &control,
        Update::SemanticAction {
            intent: "focus_window".into(),
            target: "editor".into(),
            expected_effect: "focus editor".into(),
        },
    )
    .await;
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    assert!(desktop.io.checks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn excluded_apps_reject_the_full_source_before_roi_or_differential_publication() {
    let desktop = Arc::new(FakeDesktop::new());
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.privacy.excluded_apps = vec!["Private".into()];
    cfg.session_events.enabled = true;
    let editor = FocusCandidate {
        id: "1".into(),
        title: "Draft".into(),
        app: Some("editor".into()),
        class: None,
    };
    let private = FocusCandidate {
        id: "2".into(),
        title: "Private document".into(),
        app: Some("private".into()),
        class: None,
    };
    let unknown = FocusCandidate {
        id: "3".into(),
        title: "Unknown document".into(),
        app: None,
        class: None,
    };
    let foreground = WindowInfo {
        id: editor.id.clone(),
        title: editor.title.clone(),
        app: editor.app.clone(),
        bounds: Some(Rect {
            x: 0,
            y: 0,
            width: 128,
            height: 128,
        }),
        editable: None,
    };
    desktop.set_active_window(Some(foreground.clone()));
    desktop.set_windows(Some(vec![editor.clone()]));
    let control = start_control(
        cfg,
        desktop.clone(),
        io.clone(),
        None,
        ModelBundle {
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let host = LocalHost::new(control.clone());
    let roi = Rect {
        x: 0,
        y: 0,
        width: 10,
        height: 10,
    };
    let ObserveResult::Full(mut initial) = host
        .observe_since(Default::default(), Some(roi), None)
        .await
        .unwrap()
    else {
        panic!("missing initial full observation")
    };
    let token = initial.take_observe_token().unwrap();
    assert_eq!(initial.observation_id, 1);

    // A visible background window participates in whole-display coverage even
    // when only the editor's small ROI is requested. Unknown identity also fails closed.
    for windows in [
        Some(vec![editor.clone(), private.clone()]),
        Some(vec![editor.clone(), unknown]),
        None,
    ] {
        desktop.set_windows(windows.clone());
        assert!(matches!(control.observe_roi(Default::default(), roi).await,
            Err(ControlError::Desktop(DesktopError::Unavailable(reason)))
            if reason.contains("App exclusion coverage")));
        assert!(
            host.observe_since(Default::default(), Some(roi), Some(token.clone()))
                .await
                .is_err()
        );
        assert!(desktop.observe_passive(Default::default()).await.is_err());
        if windows.is_some() {
            assert_eq!(
                desktop.list_windows().await.unwrap().unwrap().as_slice(),
                std::slice::from_ref(&editor)
            );
        }
        assert_eq!(desktop.observation_metadata().len(), 1);
        assert_eq!(host.jpeg_encodes(), 1);
    }

    // Even a known excluded foreground entirely outside the ROI withholds the source.
    desktop.set_windows(Some(vec![editor.clone(), private.clone()]));
    desktop.set_active_window(Some(WindowInfo {
        id: private.id,
        title: private.title,
        app: private.app,
        editable: None,
        bounds: Some(Rect {
            x: 500,
            y: 500,
            width: 100,
            height: 100,
        }),
    }));
    assert!(host.observe(Default::default(), Some(roi)).await.is_err());
    assert_eq!(desktop.observation_metadata().len(), 1);

    desktop.set_windows(Some(vec![editor]));
    desktop.set_active_window(Some(foreground));
    let recovered = host.observe(Default::default(), Some(roi)).await.unwrap();
    assert_eq!(recovered.observation_id, 2);
    assert_eq!(recovered.active_window.unwrap().title, "Draft");
    assert_eq!(desktop.observation_metadata().len(), 2);
    let published = control
        .session_events()
        .await
        .unwrap()
        .read_after(0)
        .into_iter()
        .filter_map(|event| match event.fact {
            SessionFact::ObservationPublished { observation, .. } => {
                Some(observation.observation_id.get())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(published, [1, 2]);

    let unconfigured = FakeDesktop::new();
    assert_eq!(
        unconfigured.check_app_exclusion(roi, &["private".into()]),
        CheckResult::Unavailable
    );
    assert!(unconfigured.observe(Default::default()).await.is_ok());
}

#[test]
fn excluded_or_unidentified_application_cannot_start_semantic_traversal() {
    use deskdive::desktop::semantic::{SnapshotBuilder, SnapshotLimits};
    let binding = FakeDesktop::new().binding().reference;
    let limits = SnapshotLimits {
        nodes: 8,
        depth: 2,
        string_bytes: 256,
        timeout: Duration::from_secs(1),
    };
    let exclusions = ["Private".to_owned()];
    for app in [None, Some(""), Some("PRIVATE"), Some("editor")] {
        let builder = SnapshotBuilder::new(
            binding,
            1,
            WindowIdentity {
                id: "focus".into(),
                app: app.map(str::to_owned),
                process_id: None,
                lifetime: None,
            },
            &exclusions,
            limits,
            Instant::now(),
        );
        if app == Some("editor") {
            assert!(builder.is_ok());
        } else {
            assert!(
                matches!(builder, Err(DesktopError::Unavailable(reason)) if reason == "Application excluded")
            );
        }
    }
}
