//! One supervised process per decision, one JSON line in each direction.
//! The private exchange correlates the reply to the exact local request.
//! Replies contain only "verdict" (pass, require_review or deny).
use std::io::Write;

use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use super::{ActionClass, Effect, PolicyDecision, PolicyReason, PolicyRequest, StepRef};
use crate::{
    config::ExternalPolicy,
    control::SurfaceBindingRef,
    desktop::ObservationRef,
    subprocess::{HelperConfig, HelperKind, STATELESS_TIMEOUT, Supervisor},
};

const REQUEST_LIMIT: usize = 8192;
const REPLY_LIMIT: usize = 256;

/// Never serialize the action payload, full URL, or native probe data.
#[derive(Serialize)]
struct Request<'a> {
    schema: u8,
    step: &'a StepRef,
    effect: Effect,
    action: ActionClass,
    binding: SurfaceBindingRef,
    observation: ObservationRef,
    app: Option<&'a str>,
    url_host: Option<String>,
    #[serde(with = "crate::decimal")]
    policy_revision: u64,
}

impl Request<'_> {
    fn encode(&self) -> Option<Vec<u8>> {
        let mut bytes = vec![0; REQUEST_LIMIT];
        let mut remaining = bytes.as_mut_slice();
        serde_json::to_writer(&mut remaining, self).ok()?;
        remaining.write_all(b"\n").ok()?;
        let used = REQUEST_LIMIT - remaining.len();
        bytes.truncate(used);
        Some(bytes)
    }
}

fn parse(line: &[u8]) -> Option<PolicyDecision> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reply<'a> {
        verdict: &'a str,
    }
    // The supervisor withholds evaluator output until successful exit and EOF.
    if line.len() > REPLY_LIMIT
        || line.contains(&b'\n')
        || !line.trim_ascii_start().starts_with(b"{")
    {
        return None;
    }
    match serde_json::from_slice::<Reply>(line).ok()?.verdict {
        "pass" => Some(PolicyDecision::Pass),
        "require_review" => Some(PolicyDecision::RequireReview),
        "deny" => Some(PolicyDecision::Deny(PolicyReason::ExternalDenied)),
        _ => None,
    }
}

pub(super) async fn evaluate(
    supervisor: Option<&dyn Supervisor>,
    config: ExternalPolicy,
    request: &PolicyRequest,
    (effect, action): (Effect, ActionClass),
    policy_revision: u64,
    cancel: &CancellationToken,
) -> PolicyDecision {
    let unavailable = PolicyDecision::Deny(PolicyReason::EvaluatorUnavailable);
    if Instant::now() >= request.expires_at {
        return PolicyDecision::Deny(PolicyReason::Expired);
    }
    let deadline = request.expires_at.min(Instant::now() + STATELESS_TIMEOUT);
    // Dropping the exchange also signals teardown during spawn or a blocked
    // write. The supervisor reaps independently, even if this task is dropped.
    let child = cancel.child_token();
    let _cleanup = child.clone().drop_guard();
    let exchange = async {
        let supervisor = supervisor?;
        let input = Request {
            schema: 1,
            step: &request.step,
            effect,
            action,
            binding: request.target.evidence.binding,
            observation: request.target.observation,
            app: request.app(),
            url_host: request.url_host(),
            policy_revision,
        }
        .encode()?;
        let helper = supervisor
            .spawn(
                HelperConfig {
                    kind: HelperKind::PolicyEvaluator,
                    program: config.program.into(),
                    args: config.args.into_iter().map(Into::into).collect(),
                    timeout: STATELESS_TIMEOUT,
                    max_input_bytes: REQUEST_LIMIT,
                    max_output_bytes: REPLY_LIMIT,
                },
                child,
            )
            .await
            .ok()?;
        helper.send(input).await.ok()?;
        parse(&helper.receive().await.ok()?)
    };
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        _ = sleep_until(deadline) => None,
        response = exchange => response,
    };
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return unavailable;
    }
    response.unwrap_or(unavailable)
}
