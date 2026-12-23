use super::*;
use crate::{
    config::ExternalPolicy,
    subprocess::{Helper, HelperConfig, HelperError, HelperKind, STATELESS_TIMEOUT},
};
use futures::future::BoxFuture;
use std::sync::{Arc, OnceLock};

#[derive(Clone)]
enum Mock {
    Reply(&'static [u8]),
    SpawnFailed,
    Disconnect,
    Stall(Arc<OnceLock<CancellationToken>>),
    NoIo,
}

impl Supervisor for Mock {
    fn spawn(
        &self,
        config: HelperConfig,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Box<dyn Helper>, HelperError>> {
        assert_eq!(config.kind, HelperKind::PolicyEvaluator);
        assert_eq!(config.timeout, STATELESS_TIMEOUT);
        assert_eq!(config.program.to_str(), Some("evaluator"));
        assert_eq!(config.args, ["--local"]);
        assert!(config.max_input_bytes > 0 && config.max_output_bytes > 0);
        Box::pin(async move {
            match self {
                Self::NoIo => panic!("policy I/O was forbidden"),
                Self::SpawnFailed => return Err(HelperError::SpawnFailed),
                Self::Stall(token) => token.set(cancel).unwrap(),
                _ => {}
            }
            Ok(Box::new(self.clone()) as Box<dyn Helper>)
        })
    }
}

impl Helper for Mock {
    fn send(&self, input: Vec<u8>) -> BoxFuture<'_, Result<(), HelperError>> {
        assert!(input.ends_with(b"\n"));
        let body: serde_json::Value = serde_json::from_slice(&input).unwrap();
        assert_eq!(body["step"]["proposal_id"], "4");
        assert_eq!(body["policy_revision"], "7");
        assert_eq!(body["effect"], "desktop_input");
        assert_eq!(body["action"], "open_url");
        assert_eq!(body["url_host"], "docs.example");
        assert!(!body.to_string().contains("private"));
        Box::pin(async { Ok(()) })
    }

    fn receive(&self) -> BoxFuture<'_, Result<Vec<u8>, HelperError>> {
        Box::pin(async move {
            match self {
                // Model the stateless pipe, which withholds unterminated output.
                Self::Reply(bytes) => bytes
                    .strip_suffix(b"\n")
                    .map(<[u8]>::to_vec)
                    .ok_or(HelperError::Exited),
                Self::Disconnect => Err(HelperError::Exited),
                Self::Stall(_) => std::future::pending().await,
                _ => unreachable!(),
            }
        })
    }

    fn cancel(&self) {}
}

fn configured() -> PolicyGate {
    let mut policy = gate();
    policy.settings.external = Some(ExternalPolicy {
        program: "evaluator".into(),
        args: vec!["--local".into()],
    });
    policy
}

fn open_url() -> PolicyRequest {
    request(PolicyAction::Native(ResolvedStep::OpenUrl(
        "https://docs.example/private?private".into(),
    )))
}

#[tokio::test]
async fn evaluator_can_escalate_or_deny_but_never_waive_review() {
    let gate = configured();
    let mut state = PolicyState::default();
    for (line, expected) in [
        (b"{\"verdict\":\"pass\"}\n".as_slice(), Pass),
        (
            b"{\"verdict\":\"require_review\"}\n",
            PolicyDecision::RequireReview,
        ),
        (b"{\"verdict\":\"deny\"}\n", Deny(ExternalDenied)),
    ] {
        let mock = Mock::Reply(line);
        let result = gate
            .evaluate(
                &mut state,
                open_url(),
                Some(Arc::new(mock)),
                CancellationToken::new(),
            )
            .await;
        assert_eq!(result.decision(), expected);
    }
    state.config.review_actions.push(ActionClass::OpenUrl);
    let pass = Mock::Reply(b"{\"verdict\":\"pass\"}\n");
    let result = gate
        .evaluate(
            &mut state,
            open_url(),
            Some(Arc::new(pass)),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(
        result.decision(),
        PolicyDecision::RequireReview {
            source: ReviewSource::LocalPolicy,
            reason: ReviewReason::ActionRestricted,
        }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn pass_requires_a_successful_evaluator_exit() {
    for (status, expected) in [(0, Pass), (1, Deny(EvaluatorUnavailable))] {
        let mut gate = configured();
        gate.settings.external = Some(ExternalPolicy {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!(r#"read -r request; echo '{{"verdict":"pass"}}'; exit {status}"#),
            ],
        });
        let result = gate
            .evaluate(
                &mut PolicyState::default(),
                open_url(),
                Some(Arc::new(crate::subprocess::OsSupervisor)),
                CancellationToken::new(),
            )
            .await;
        assert_eq!(result.decision(), expected);
    }
}

#[tokio::test]
async fn missing_or_malformed_replies_fail_closed() {
    let gate = configured();
    let mut state = PolicyState::default();
    assert_eq!(
        local(&gate, &mut state, open_url()).await,
        Deny(EvaluatorUnavailable)
    );
    for mock in [
        Mock::SpawnFailed,
        Mock::Disconnect,
        Mock::Reply(b""),
        Mock::Reply(b"{\"verdict\":\"allow\"}\n"),
        Mock::Reply(b"{\"verdict\":\"pass\",\"approve\":true}\n"),
        Mock::Reply(b"{\"verdict\":\"pass\",\"verdict\":\"deny\"}\n"),
        Mock::Reply(b"{\"verdict\":\"pass\"}\n{}\n"),
        Mock::Reply(b"[\"pass\"]\n"),
        Mock::Reply(b"{\"verdict\":\"pass\"}"),
        Mock::Reply(&[b' '; 4096]),
    ] {
        let result = gate
            .evaluate(
                &mut state,
                open_url(),
                Some(Arc::new(mock)),
                CancellationToken::new(),
            )
            .await;
        assert_eq!(result.decision(), Deny(EvaluatorUnavailable));
        assert_eq!(
            result.decision().restrict(Allow, None),
            Err(RefusalCode::PolicyUnavailable)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_and_cancellation_signal_teardown_without_waiting_for_it() {
    let gate = configured();
    let mut state = PolicyState::default();
    let started = Instant::now();
    let token = Arc::new(OnceLock::new());
    let stalled = Arc::new(Mock::Stall(token.clone()));
    let result = gate
        .evaluate(
            &mut state,
            open_url(),
            Some(stalled),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(result.decision(), Deny(EvaluatorUnavailable));
    assert_eq!(started.elapsed(), STATELESS_TIMEOUT);
    assert!(token.get().unwrap().is_cancelled());

    let token = Arc::new(OnceLock::new());
    let stalled = Arc::new(Mock::Stall(token.clone()));
    let cancel = CancellationToken::new();
    let mut pending =
        Box::pin(gate.evaluate(&mut state, open_url(), Some(stalled), cancel.clone()));
    assert!(futures::poll!(&mut pending).is_pending());
    let now = Instant::now();
    cancel.cancel();
    assert_eq!(pending.await.decision(), Deny(EvaluatorUnavailable));
    assert_eq!(now.elapsed(), std::time::Duration::ZERO);
    assert!(token.get().unwrap().is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn priority_paths_bypass_rules_and_io_while_an_evaluator_is_stalled() {
    use PolicyAction::*;
    let mut gate = configured();
    let mut state = PolicyState::default();
    let token = Arc::new(OnceLock::new());
    let stalled = Arc::new(Mock::Stall(token.clone()));
    let mut pending = Box::pin(gate.evaluate(
        &mut state,
        open_url(),
        Some(stalled),
        CancellationToken::new(),
    ));
    assert!(futures::poll!(&mut pending).is_pending());
    assert!(!ReadOnly.bypasses_policy());
    assert!(!Hold(hold()).bypasses_policy());
    let start = Instant::now();
    gate.settings.allowed_apps.push("other".into());
    for action in [Stop, Pause, Revoke, Release, ReleaseAll, HeldInputCleanup] {
        assert!(action.bypasses_policy());
        let mut req = request(action);
        req.expires_at = start;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = gate
            .evaluate(&mut state, req.clone(), Some(Arc::new(Mock::NoIo)), cancel)
            .await;
        assert_eq!(result.decision(), Pass);
        assert_eq!(gate.recheck(&mut state, &result, &req), Ok(Pass));
    }
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);
    drop(pending);
    assert!(token.get().unwrap().is_cancelled());
}

#[tokio::test]
async fn strict_entry_denial_and_oversized_requests_never_spawn() {
    let mut gate = configured();
    gate.settings.require_verified_non_protected_entry = true;
    let mut state = PolicyState {
        platform: EntryPlatform::MacOs,
        unknown_text_focus: UnknownTextFocus::Confirm,
        ..Default::default()
    };
    let mut req = request(PolicyAction::Native(ResolvedStep::Text("x".into())));
    req.entry = Some(entry(EntrySource::Ax, EntryState::UnknownFocus, 1));
    let no_io = Arc::new(Mock::NoIo);
    let result = gate
        .evaluate(
            &mut state,
            req,
            Some(no_io.clone()),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(result.decision(), Deny(EntryEvidenceRequired));
    let mut huge = open_url();
    huge.step.origin.session_id = "a".repeat(65536);
    let result = gate
        .evaluate(&mut state, huge, Some(no_io), CancellationToken::new())
        .await;
    assert_eq!(result.decision(), Deny(EvaluatorUnavailable));
}
