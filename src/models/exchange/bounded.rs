//! Bounded requests share admission, usage settlement and record framing.
//! HTTP brains also share one transcript, tool and retry lifecycle.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use futures::{FutureExt, StreamExt};
use reqwest::RequestBuilder;
use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::{Instant, timeout_at};

use super::{
    ExchangeContext, ExchangeSnapshot, LiveContext, ResponseBinding,
    usage::{Billing, gemini_usage},
};
use crate::{
    config::{EpochSnapshot, ProviderCacheConfig},
    context::BudgetAction,
    control::{Evidence, ResultMsg},
    models::{
        Brain, BrainEvent, BrainInput, CapabilityRole, Ctx, Input, ModelError, Output,
        ProfileConfig, Verdict,
        brain::{
            MotorMode, Usage, UsageMeter, Vision, anthropic,
            chat::Call,
            history::{
                EpochRotationReason, HttpEpoch, SessionMemory, declarations_for_mode, load_memory,
            },
            media, ollama,
            tools::{self, FinishOnSuccess, Scene},
            trace,
            transport::{
                AttemptError, Events, Records, Recovery, Transport, invalid_response, output,
            },
        },
    },
};

pub(in crate::models) enum Reports<'a> {
    Cumulative(Option<&'a UsageMeter>),
    Gateway(Option<&'a UsageMeter>),
}

pub(in crate::models) fn request_timeout(billing: &Billing, profile_secs: Option<u64>) -> Duration {
    Duration::from_secs(
        billing
            .route()
            .map(|r| r.timeout_secs)
            .or(profile_secs)
            .unwrap_or(60),
    )
}

/// Provider counters are cumulative within one attempt. The last report
/// survives cancellation, invalid tools and rate-limited retries.
pub(in crate::models) struct BoundedWire<'a> {
    records: Records,
    deadline: Instant,
    billing: &'a Billing,
    _permit: Option<MutexGuard<'a, ()>>,
    reports: Reports<'a>,
    report: Value,
    anthropic: bool,
}

impl<'a> BoundedWire<'a> {
    pub(in crate::models) async fn start(
        ctx: &Ctx,
        billing: &'a Billing,
        timeout_secs: Option<u64>,
        reports: Reports<'a>,
        request: impl FnOnce() -> RequestBuilder,
    ) -> Result<Self, AttemptError> {
        Self::start_checked(ctx, billing, timeout_secs, reports, || Ok(request())).await
    }

    async fn start_checked(
        ctx: &Ctx,
        billing: &'a Billing,
        timeout_secs: Option<u64>,
        reports: Reports<'a>,
        request: impl FnOnce() -> Result<RequestBuilder, ModelError>,
    ) -> Result<Self, AttemptError> {
        // A fresh deadline covers admission, headers and the entire response body.
        let deadline = Instant::now()
            .checked_add(request_timeout(billing, timeout_secs))
            .unwrap_or(ctx.deadline);
        let (permit, records) = timeout_at(deadline, async {
            let permit = billing.reserve_http().await?;
            ctx.check_budget()?;
            let request = request()?;
            trace::http_request();
            Ok::<_, AttemptError>((permit, Records::attempt(request).await?))
        })
        .await
        .map_err(|_| ModelError::DeadlineExceeded)??;
        Ok(Self {
            records,
            deadline,
            billing,
            _permit: permit,
            reports,
            report: Value::Null,
            anthropic: false,
        })
    }

    pub(in crate::models) async fn next(&mut self) -> Result<Option<Value>, AttemptError> {
        let Some(mut event) = timeout_at(self.deadline, self.records.next_attempt())
            .await
            .map_err(|_| ModelError::DeadlineExceeded)??
        else {
            return Ok(None);
        };
        if let Reports::Gateway(meter) = self.reports {
            self.billing.gateway_usage(meter, &event);
        } else if event.get("usageMetadata").is_some() {
            self.report = gemini_usage(&event["usageMetadata"]);
        } else if event.get("eval_count").is_some() || event.get("prompt_eval_count").is_some() {
            self.report = ollama::usage(&event);
        } else if event.pointer("/message/usage").is_some() || self.anthropic {
            self.anthropic = true;
            anthropic::read_usage(&mut self.report, &event);
        } else if event["response"]["usage"].is_object() {
            self.report = event["response"]["usage"].take();
        } else if event["usage"].is_object() {
            self.report = event["usage"].take();
        }
        Ok(Some(event))
    }
}

impl Drop for BoundedWire<'_> {
    fn drop(&mut self) {
        if self.report.is_object() {
            if self.anthropic {
                anthropic::usage(&mut self.report);
            }
            if let Reports::Cumulative(Some(meter)) = self.reports {
                meter.record(&self.report);
            }
            self.billing.settle_usage(&self.report);
        }
    }
}

pub(in crate::models) struct Assistant {
    pub text: String,
    pub calls: Vec<Call>,
    pub items: Vec<Value>,
}

pub(in crate::models) trait Codec: Clone + Send + Sync + 'static {
    type Reply: Default + Send;
    const CHAT: bool = false;
    fn drain_usage(&self) -> bool {
        true
    }

    fn user(&self, text: &str) -> Value;
    fn attach_image(
        &self,
        turn: &mut Vec<Value>,
        data: &str,
        detail: &str,
    ) -> Result<(), ModelError>;
    fn answer(&self, call: &Call, result: &Value) -> Value;
    fn answers(&self, items: Vec<Value>) -> Vec<Value> {
        items
    }
    fn request(
        &self,
        config: &Settings,
        tools: Vec<Value>,
        epoch: &HttpEpoch,
        messages: Vec<Value>,
    ) -> Result<RequestBuilder, ModelError>;
    fn absorb(&self, reply: &mut Self::Reply, record: Value) -> Result<bool, AttemptError>;
    fn text(reply: &Self::Reply) -> &str;
    fn finish(
        &self,
        reply: Self::Reply,
        completed: bool,
        done: bool,
    ) -> Result<Assistant, ModelError>;
}

#[derive(Clone)]
pub(in crate::models) struct Settings {
    pub transport: Transport,
    pub model: Option<String>,
    pub motor: MotorMode,
    pub cache: ProviderCacheConfig,
    vision: Vision,
    timeout_secs: Option<u64>,
    blocks: bool,
    still: bool,
    billing: Billing,
    usage: UsageMeter,
}

type Sessions = Mutex<HashMap<String, Arc<Mutex<Transcript>>>>;

// Excludes tools, durable references and the live tail. Rebuilding keeps just
// Owner's bounded fold (at most 2,000 characters, even for multibyte text).
const REPLAY_HIGH_WATER: usize = 64 * 1024;

#[derive(Clone)]
pub(in crate::models) struct Client<C> {
    config: Settings,
    codec: C,
    sessions: Arc<Sessions>,
}

#[derive(Default)]
struct Transcript {
    epoch: HttpEpoch,
    projection: Option<Arc<EpochSnapshot>>,
    replay_bytes: usize,
    still: bool,
    response: Option<ResponseBinding>,
    messages: Vec<Value>,
    pending: Vec<Call>,
    finish_rule: FinishOnSuccess,
    results: Vec<Value>,
    scene: Scene,
    seq: u64,
    generation: Option<u64>,
    completed: usize,
}

/// Only items enter replay. Each attempt attaches the live frame to a fresh payload.
struct Turn<'a> {
    items: Vec<Value>,
    image: Option<String>,
    scene: Scene,
    live: Option<String>,
    owner: Option<(&'a ExchangeContext, &'a ResponseBinding)>,
}

// Owner learns the installed HTTP epoch through EpochStarted. This can update
// the opening binding while the same response is streaming.
fn same_response(expected: &ResponseBinding, current: &ResponseBinding, epoch: &HttpEpoch) -> bool {
    let mut installed = expected.exchange;
    installed.connection_id = epoch.id().connection_id;
    installed.prompt_epoch = epoch.id().prompt_epoch;
    expected.origin == current.origin
        && (current.exchange == expected.exchange || current.exchange == installed)
}

impl Turn<'_> {
    fn check_response(&self, epoch: &HttpEpoch) -> Result<(), ModelError> {
        if let Some((owner, expected)) = self.owner
            && !owner
                .latest()
                .is_some_and(|current| same_response(expected, &current.response, epoch))
        {
            return Err(ModelError::Cancelled);
        }
        Ok(())
    }
}

fn live_context(live: &LiveContext, item: &BrainInput) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(objective) = &live.objective
        && !matches!(item, BrainInput::Text(text) if text == objective)
    {
        lines.push(format!("Current objective: {}", json!(objective)));
    }
    for (kind, text) in live.pins.entries() {
        lines.push(format!("{kind:?}: {}", json!(text)));
    }
    for task in &live.tasks {
        lines.push(format!(
            "Task outcome: {}",
            json!({
                "effect":task.effect, "dispatch":task.dispatch,
                "verification":task.verification, "refusal":task.refusal,
            })
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

enum AfterTools {
    Pending,
    Respond(Vec<Value>),
    Finished,
}

impl Transcript {
    fn enter(
        &mut self,
        generation: u64,
        response: Option<&ResponseBinding>,
    ) -> Result<(), ModelError> {
        if self.generation.is_some_and(|last| last > generation) {
            return Err(ModelError::Cancelled);
        }
        // A replacement exchange cannot inherit an old rotation grant.
        if let Some(old) = &self.response
            && response.is_none_or(|new| new.exchange.exchange_id != old.exchange.exchange_id)
            && self.epoch.retire_rotation()
        {
            self.projection = None;
        }
        let changed = match (&self.response, response) {
            (Some(expected), Some(current)) => !same_response(expected, current, &self.epoch),
            (None, None) => false,
            _ => true,
        };
        if self.generation != Some(generation) || changed {
            // Never replay unanswered tools on a new generation.
            self.messages.truncate(self.completed);
            self.epoch.abort_staged();
            self.pending.clear();
            self.finish_rule = FinishOnSuccess::Never;
            self.results.clear();
            self.generation = Some(generation);
            self.scene = Scene::default();
        }
        self.response = response.cloned();
        Ok(())
    }

    async fn prepare(
        &mut self,
        ctx: &Ctx,
        item: &BrainInput,
        owner: Option<&ExchangeSnapshot>,
        config: &Settings,
        events: &Events<BrainEvent>,
    ) -> Result<bool, ModelError> {
        let idle = self.pending.is_empty();
        if matches!(item, BrainInput::FlushEpoch { .. }) {
            return self
                .epoch
                .prepare(ctx, item, idle, &config.usage, events)
                .await;
        }

        let mut installed = false;
        if let Some(owner) = owner
            && idle
        {
            let next = &owner.handover.snapshot;
            let reload = self
                .epoch
                .pending_rotation()
                .filter(|r| r.reason == EpochRotationReason::MemoryReloaded);
            let rebuild = match item {
                // The flush snapshot predates the drain. Owner may have committed
                // another turn before granting this specific memory rotation.
                BrainInput::RotateEpoch(rotation) => reload == Some(*rotation),
                // A dormant HTTP exchange may have offered its barrier while
                // Owner was busy observing. The next idle prompt must install
                // the latest Owner projection before it can upload anything.
                _ if reload.is_some() => matches!(item, BrainInput::Text(_)),
                _ => self.projection.as_ref().is_none_or(|previous| {
                    previous.execution_mode != ctx.execution_mode
                        || self.still != config.still
                        || previous.memory.is_some() != ctx.memory.enabled
                        || previous
                            .memory
                            .as_ref()
                            .is_some_and(|m| m.profile != ctx.memory.profile)
                        || (ctx.memory.enabled
                            && next.memory.is_some()
                            && previous.memory != next.memory)
                        || (matches!(item, BrainInput::Text(_))
                            && BudgetAction::per_request(self.replay_bytes, REPLAY_HIGH_WATER)
                                == BudgetAction::RebuildPrompt)
                }),
            };
            if rebuild {
                let mut snapshot = next.clone();
                snapshot.execution_mode = ctx.execution_mode;
                if let Some(memory) = &snapshot.memory
                    && ctx.memory.enabled
                {
                    if memory.profile != ctx.memory.profile {
                        return Err(ModelError::Config("Memory profile mismatch".into()));
                    }
                } else {
                    snapshot.memory = load_memory(ctx).await?;
                }
                let snapshot = Arc::new(snapshot);
                let folded = SessionMemory::from_summary(&snapshot.summary);
                if self.epoch.install(ctx, snapshot.clone(), folded) {
                    config.usage.record_rotation();
                }
                self.projection = Some(snapshot);
                installed = true;
            }
        }

        // Also resets any unacknowledged delivery left by a failed request.
        let rotated = self
            .epoch
            .prepare(ctx, item, idle, &config.usage, events)
            .await?;
        if rotated {
            self.projection = owner.map(|s| Arc::new(s.handover.snapshot.clone()));
        }
        if installed || rotated {
            self.still = config.still;
            self.messages.clear();
            self.completed = 0;
            self.replay_bytes = self.projection.as_ref().map_or(0, |s| s.summary.len());
            self.scene = Scene::default();
        }
        if installed {
            self.epoch.announce(events).await?;
        }
        Ok(installed || rotated)
    }

    fn stage(&mut self, item: &BrainInput, answer: &str) {
        // Only standalone clients fold turns locally. Owner supplies committed
        // history at the next installation, independent of local eviction.
        if self.response.is_none() {
            self.epoch.stage(item, answer);
        }
    }

    fn commit(&mut self) {
        if self.response.is_some() {
            let items = &self.messages[self.completed..];
            self.replay_bytes += serde_json::to_vec(items).expect("JSON values").len();
        } else {
            self.epoch.commit_staged();
        }
        self.completed = self.messages.len();
    }

    fn tool_results(
        &mut self,
        codec: &impl Codec,
        id: &str,
        result: &ResultMsg,
    ) -> Result<AfterTools, ModelError> {
        let next = self
            .pending
            .get(self.results.len())
            .filter(|call| call.id == id)
            .ok_or_else(|| ModelError::Protocol("Unexpected tool result".into()))?;
        let finish = self.pending.len() == 1
            && matches!(
                (self.finish_rule, result),
                (FinishOnSuccess::OnExecuted, ResultMsg::Executed { .. })
                    | (
                        FinishOnSuccess::OnConfirmed,
                        ResultMsg::Verified(Evidence {
                            verdict: Verdict::Confirmed { .. },
                            ..
                        })
                    )
            );
        let answer = codec.answer(next, &result.wire_payload());
        if self.results.len() + 1 < self.pending.len() {
            self.results.push(answer);
            return Ok(AfterTools::Pending);
        }
        // Keep the final output staged until the server accepts it.
        let mut answers = self.results.clone();
        answers.push(answer);
        let answers = codec.answers(answers);
        if finish {
            self.messages.extend(answers);
            self.pending.clear();
            self.results.clear();
            self.finish_rule = FinishOnSuccess::Never;
            return Ok(AfterTools::Finished);
        }
        Ok(AfterTools::Respond(answers))
    }
}

impl<C: Codec> Client<C> {
    pub(in crate::models) fn create(
        codec: C,
        transport: Transport,
        profile: &ProfileConfig,
        motor: MotorMode,
        mut vision: Vision,
    ) -> Result<Self, ModelError> {
        if transport.websocket() {
            return Err(ModelError::Config("Expected an HTTP model endpoint".into()));
        }
        if let Some(edge) = profile.vision_max_edge {
            vision.vision_max_edge = edge;
        }
        Ok(Self {
            config: Settings {
                transport,
                model: profile.model_id(),
                motor,
                cache: profile.cache.clone().unwrap_or_default(),
                vision: vision.validate()?,
                timeout_secs: profile.timeout_secs,
                blocks: false,
                still: false,
                billing: Billing::default(),
                usage: UsageMeter::default(),
            },
            codec,
            sessions: Arc::default(),
        })
    }

    pub(in crate::models) fn routed(mut self, billing: Billing, blocks: bool) -> Self {
        let config = &mut self.config;
        // A local engine without a model selector must stay unnamed even
        // when it speaks a protocol whose hosted preset has a default.
        if let Some(route) = billing.route() {
            config.model.clone_from(&route.model);
            if let Some(edge) = route.vision_max_edge {
                config.vision.vision_max_edge = edge;
            }
        }
        config.billing = billing;
        config.blocks = blocks;
        self
    }

    fn request(&self, history: &Transcript, turn: &Turn<'_>) -> Result<RequestBuilder, ModelError> {
        let cfg = &self.config;
        let epoch = &history.epoch;
        let mut tools = declarations_for_mode(cfg.motor, epoch.mode(), cfg.blocks, cfg.still);
        if C::CHAT && epoch.mode() != crate::control::ExecutionMode::Guide {
            tools::allow_finish_on_success(&mut tools);
        }
        let mut messages: Vec<_> = history
            .messages
            .iter()
            .chain(&turn.items)
            .cloned()
            .collect();
        if let Some(context) = &turn.live {
            messages.push(self.codec.user(context));
        }
        if let Some(image) = &turn.image {
            self.codec
                .attach_image(&mut messages, image, &cfg.vision.image_detail)?;
        }
        self.codec.request(cfg, tools, epoch, messages)
    }

    async fn complete(
        &self,
        ctx: &Ctx,
        history: &Transcript,
        retry: bool,
        turn: &Turn<'_>,
        events: &Events<BrainEvent>,
    ) -> Result<Assistant, AttemptError> {
        let cfg = &self.config;
        let mut wire = BoundedWire::start_checked(
            ctx,
            &cfg.billing,
            cfg.timeout_secs,
            Reports::Cumulative(Some(&cfg.usage)),
            || {
                turn.check_response(&history.epoch)?;
                let request = self.request(history, turn)?;
                if retry {
                    cfg.usage.record_retry();
                }
                history.epoch.count_upload(&cfg.usage);
                Ok(request)
            },
        )
        .await?;
        let mut reply = C::Reply::default();
        let mut completed = false;
        while let Some(record) = wire.next().await.map_err(|e| {
            if C::text(&reply).is_empty() {
                e
            } else {
                e.non_retryable()
            }
        })? {
            if completed {
                continue;
            }
            let offset = C::text(&reply).len();
            completed = self
                .codec
                .absorb(&mut reply, record)
                .map_err(|e| if offset == 0 { e } else { e.non_retryable() })?;
            let delta = &C::text(&reply)[offset..];
            if !delta.is_empty() {
                turn.check_response(&history.epoch)?;
                events.emit(BrainEvent::TextDelta(delta.into())).await?;
            }
            if completed && !self.codec.drain_usage() {
                break;
            }
        }
        turn.check_response(&history.epoch)?;
        Ok(self.codec.finish(reply, completed, wire.records.done)?)
    }

    async fn respond(
        &self,
        ctx: &Ctx,
        history: &mut Transcript,
        mut turn: Turn<'_>,
        item: &BrainInput,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        let config = &self.config;
        let mut recovery = Recovery::default();
        let (calls, updates, finish_rule, text) = loop {
            let reply = match self
                .complete(ctx, history, recovery.attempts() > 0, &turn, events)
                .await
            {
                Ok(reply) => reply,
                Err(e) if e.limited => {
                    recovery.retry(e.error)?;
                    tokio::time::sleep(std::time::Duration::from_millis(
                        100 * recovery.attempts() as u64,
                    ))
                    .await;
                    continue;
                }
                Err(e) => return Err(e.error),
            };
            let mut ids = HashSet::new();
            if reply
                .calls
                .iter()
                .any(|c| c.id.trim().is_empty() || !ids.insert(&c.id))
            {
                return Err(invalid_response());
            }
            turn.items.extend(reply.items);
            match history.epoch.batch(
                config.motor,
                reply.calls.iter(),
                C::CHAT,
                config.blocks,
                config.still,
            ) {
                Ok((updates, finish)) => break (reply.calls, updates, finish, reply.text),
                Err(batch) => {
                    // A malformed export may contain a path. Never echo or persist
                    // its raw arguments in a correction request.
                    if reply
                        .calls
                        .iter()
                        .any(|call| call.name == "save_screenshot")
                    {
                        return Err(batch.error);
                    }
                    recovery.retry(batch.error)?;
                    let answers = reply
                        .calls
                        .iter()
                        .zip(batch.responses)
                        .map(|(call, feedback)| self.codec.answer(call, &feedback))
                        .collect();
                    turn.items.extend(self.codec.answers(answers));
                }
            }
        };
        history.epoch.accepted(events).await?;
        turn.check_response(&history.epoch)?;
        history.stage(item, &text);
        history.scene = turn.scene;
        history.messages.extend(turn.items);
        history.pending = calls;
        history.finish_rule = finish_rule;
        history.results.clear();
        if history.pending.is_empty() {
            history.commit();
            history.epoch.finished(events).await?;
        } else {
            for (call, update) in history.pending.iter().zip(updates) {
                events
                    .emit(
                        history
                            .scene
                            .event(ctx, &mut history.seq, call.id.clone(), update),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

impl<C: Codec> Brain for Client<C> {
    fn retire_session<'a>(&'a self, session_id: &'a str) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            self.sessions.lock().await.remove(session_id);
        })
    }
    fn usage(&self) -> Usage {
        self.config.usage.snapshot()
    }

    fn open(&self, mut ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let exchange = ExchangeContext::current();
        let opening_mode = ctx.execution_mode;
        let mut client = self.clone();
        client.config.still = crate::models::brain::still_enabled();
        output(ctx.clone(), move |events| async move {
            let session = client
                .sessions
                .lock()
                .await
                .entry(ctx.session_id.clone())
                .or_default()
                .clone();
            let mut input = Box::pin(input.peekable());
            let mut screen = None;
            let mut after_finish = false;
            while let Some(item) = input.next().await {
                tokio::task::consume_budget().await;
                let mut history = session.lock().await;
                let snapshot = exchange
                    .as_ref()
                    .map(|owner| {
                        owner
                            .latest()
                            .filter(|s| {
                                s.handover.role == CapabilityRole::Brain
                                    && s.response.origin.session_id == ctx.session_id
                                    && s.response.origin.generation_id >= ctx.generation_id
                            })
                            .ok_or(ModelError::Cancelled)
                    })
                    .transpose()?;
                if let Some(snapshot) = &snapshot {
                    ctx.generation_id = snapshot.response.origin.generation_id;
                    ctx.execution_mode =
                        opening_mode.max(snapshot.handover.snapshot.execution_mode);
                    if snapshot.handover.snapshot.memory.is_some() {
                        ctx.memory.snapshot = None;
                    }
                }
                history.enter(ctx.generation_id, snapshot.as_ref().map(|s| &s.response))?;
                let idle = history.pending.is_empty();
                if history
                    .prepare(&ctx, &item, snapshot.as_ref(), &client.config, &events)
                    .await?
                    && matches!(item, BrainInput::RotateEpoch(_))
                {
                    screen = None;
                }
                ctx.memory.snapshot = None;
                let items = match item {
                    BrainInput::FlushEpoch { .. }
                    | BrainInput::RotateEpoch(_)
                    | BrainInput::Pointing { .. } => continue,
                    BrainInput::Observation {
                        observation,
                        scene_revision,
                    } => {
                        screen = Some((observation, scene_revision));
                        continue;
                    }
                    BrainInput::Text(ref text) => {
                        if !idle {
                            return Err(ModelError::Protocol("Missing tool results".into()));
                        }
                        vec![client.codec.user(text)]
                    }
                    BrainInput::ToolResult {
                        ref command_id,
                        ref result,
                    } => match history.tool_results(&client.codec, command_id, result)? {
                        AfterTools::Pending => {
                            history.stage(&item, "");
                            continue;
                        }
                        AfterTools::Respond(answers) => answers,
                        AfterTools::Finished => {
                            screen = None;
                            after_finish = true;
                            history.stage(&item, "");
                            history.commit();
                            history.epoch.finished(&events).await?;
                            continue;
                        }
                    },
                    BrainInput::Audio(_) => {
                        return Err(ModelError::Config(
                            "Transcribe audio before sending it to a chat model".into(),
                        ));
                    }
                };
                let finished = std::mem::take(&mut after_finish);
                if screen.is_none() || history.pending.len() > 1 || finished || (!C::CHAT && !idle)
                {
                    for _ in 0..64 {
                        let Some(Some(BrainInput::Observation { .. })) =
                            input.as_mut().peek().now_or_never()
                        else {
                            break;
                        };
                        if let Some(BrainInput::Observation {
                            observation,
                            scene_revision,
                        }) = input.next().await
                        {
                            screen = Some((observation, scene_revision));
                        }
                    }
                }
                let mut turn = Turn {
                    items,
                    image: None,
                    scene: history.scene,
                    live: snapshot
                        .as_ref()
                        .and_then(|s| live_context(&s.handover.live, &item)),
                    owner: exchange
                        .as_ref()
                        .zip(snapshot.as_ref().map(|s| &s.response)),
                };
                if let Some((o, revision)) = screen.take() {
                    history.epoch.offer(&o, revision, &mut turn.scene);
                    turn.image =
                        Some(media::jpeg(o.frame, client.config.vision.vision_max_edge).await?);
                }
                client
                    .respond(&ctx, &mut history, turn, &item, &events)
                    .await?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
pub(in crate::models) mod tests {
    use super::*;
    use crate::{
        context::SessionContext,
        control::{ExecutionEpoch, ExecutionMode, ProposalOrigin},
        models::{
            ConnectionId,
            brain::{
                self, EpochRotation,
                history::{AnchorKind, EpochId},
            },
            exchange::ExchangeRef,
        },
        surface::SurfaceBindingRef,
    };
    use futures::{TryStreamExt, stream};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn context() -> Ctx {
        Ctx {
            session_id: "session".into(),
            generation_id: 1,
            execution_mode: Default::default(),
            command_origin: None,
            memory: Default::default(),
            budget: None,
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation_token: Default::default(),
        }
    }

    fn profile(adapter: &str, listener: &TcpListener) -> ProfileConfig {
        serde_json::from_value(json!({
            "adapter": adapter, "model": "test",
            "endpoint": format!("http://{}/v1", listener.local_addr().unwrap())
        }))
        .unwrap()
    }

    fn snapshot(session: &SessionContext, turn: u64) -> ExchangeSnapshot {
        ExchangeSnapshot {
            handover: Arc::new(session.handover(CapabilityRole::Brain, ExecutionMode::Standard)),
            response: ResponseBinding {
                exchange: ExchangeRef {
                    connection_id: ConnectionId(1),
                    prompt_epoch: EpochId(0),
                    stream_turn: turn,
                    exchange_id: 42,
                },
                origin: ProposalOrigin {
                    session_id: context().session_id,
                    epoch: ExecutionEpoch(1),
                    generation_id: turn,
                    turn_id: turn,
                },
            },
            surface: SurfaceBindingRef {
                surface_id: 12345,
                binding_generation: 1,
            },
            deadline: None,
            playback_precision: Default::default(),
            playback: None,
            tool: None,
        }
    }

    async fn reply(listener: &TcpListener, events: &[Value]) -> Value {
        let socket = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap()
            .0;
        let mut socket = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
        }
        let size = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap();
        let mut body = vec![0; size.parse().unwrap()];
        socket.read_exact(&mut body).await.unwrap();
        let data: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
            data.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    pub(in crate::models) async fn two_frames(adapter: &str, records: &[Value]) -> Value {
        use crate::desktop::{Observation, Rect};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile = profile(adapter, &listener);
        profile.thinking = Some(true);
        profile.cache = Some(ProviderCacheConfig {
            anthropic_breakpoint: Some(true),
            cache_prompt: Some(false),
            id_slot: Some(3),
            keep_alive: Some("5m".into()),
            ..Default::default()
        });
        let model = brain::build(&profile, None).unwrap();
        let frame = |id| BrainInput::Observation {
            observation: Observation {
                observation_id: id,
                captured_at: Instant::now(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                frame: Arc::new(image::RgbaImage::new(2, 2)),
                monitors: vec![],
                active_window: None,
                pointer: None,
            },
            scene_revision: id,
        };
        let input = stream::iter([
            frame(1),
            BrainInput::Text("first".into()),
            frame(2),
            frame(3),
            BrainInput::Text("second".into()),
        ]);
        let server = async {
            let first = reply(&listener, records).await;
            let second = reply(&listener, records).await;
            assert_eq!(first["tools"], second["tools"]);
            second
        };
        let (events, body) = tokio::join!(
            model.open(context(), input.boxed()).try_collect::<Vec<_>>(),
            server
        );
        let sent: Vec<_> = events
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                BrainEvent::FrameDelivery {
                    delivery: crate::frame::FrameDelivery::Sent(id),
                    ..
                } => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [1, 3]);
        assert_eq!(body.to_string().matches("/9j/").count(), 1);
        body
    }

    async fn owner_request(
        model: &dyn Brain,
        listener: &TcpListener,
        snapshot: ExchangeSnapshot,
        text: &str,
        answer: &str,
    ) -> (Vec<BrainEvent>, Value) {
        let input = stream::iter([BrainInput::Text(text.into())]).boxed();
        let (_owner, output) =
            ExchangeContext::open(snapshot, || None, || model.open(context(), input));
        let records = [json!({"choices":[{"finish_reason":"stop","delta":{"content":answer}}]})];
        let (events, body) = tokio::join!(output.try_collect(), reply(listener, &records));
        (events.unwrap(), body)
    }

    #[tokio::test]
    async fn replay_high_water_installs_the_latest_owner_fold_in_a_new_epoch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile = profile("openai-compat", &listener);
        profile.cache = Some(ProviderCacheConfig {
            cache_prompt: Some(true),
            ..Default::default()
        });
        let model = brain::build(&profile, None).unwrap();
        let mut session = SessionContext::default();
        session.commit_turn(1, "old", "seed");
        session.pin(AnchorKind::Fact, "temporary").unwrap();
        let (_, first) =
            owner_request(&*model, &listener, snapshot(&session, 2), "first", "ok").await;
        session.clear_pin(0).unwrap();
        session.commit_turn(2, "first", "ok");
        session.commit_turn(3, &"界".repeat(2_000), "");
        assert!(session.local_evictions > 0);
        let large = "x".repeat(64 * 1024);
        let (_, second) =
            owner_request(&*model, &listener, snapshot(&session, 4), "second", &large).await;
        assert_eq!(first["messages"][0], second["messages"][0]);
        assert_eq!(first["messages"][1], second["messages"][1]);
        assert_eq!(second["messages"][2]["content"], "ok");
        assert_eq!(second["messages"][3]["content"], "second");
        assert!(!second.to_string().contains("temporary"));
        assert_eq!(first["tools"], second["tools"]);
        assert_eq!(model.usage().rotations, 0);

        session.commit_turn(4, "second", &large);
        let (events, third) =
            owner_request(&*model, &listener, snapshot(&session, 5), "next", "ok").await;
        assert!(matches!(
            events.first(),
            Some(BrainEvent::EpochStarted {
                prompt_epoch: EpochId(2),
                ..
            })
        ));
        assert_eq!(model.usage().rotations, 1);
        assert_eq!(third["cache_prompt"], true);
        assert_eq!(third["messages"].as_array().unwrap().len(), 2);
        let prefix = third["messages"][0]["content"].as_str().unwrap();
        assert!(prefix.contains("second") && !prefix.contains("old"));
        assert!(prefix.len() < large.len());
    }

    #[tokio::test]
    async fn guide_rotates_before_the_restricted_tools_are_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        let (_, first) =
            owner_request(&*model, &listener, snapshot(&session, 1), "start", "ok").await;
        session.commit_turn(1, "start", "ok");
        let mut guide = snapshot(&session, 2);
        Arc::make_mut(&mut guide.handover).snapshot.execution_mode = ExecutionMode::Guide;
        let (events, second) = owner_request(&*model, &listener, guide, "look", "ok").await;
        let can_click = |body: &Value| {
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "click")
        };
        assert!(can_click(&first) && !can_click(&second));
        assert!(matches!(
            events.first(),
            Some(BrainEvent::EpochStarted {
                prompt_epoch: EpochId(2),
                ..
            })
        ));
        assert_eq!(second["messages"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn memory_rotation_uses_the_drained_owner_fold_once() {
        owner_memory_rotation(false).await;
    }

    #[tokio::test]
    async fn interrupted_memory_flush_rebuilds_before_the_replacement_exchange_uploads() {
        owner_memory_rotation(true).await;
    }

    async fn owner_memory_rotation(interrupt: bool) {
        use crate::config::{MemoryRevision, MemorySnapshot};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        session.commit_turn(1, "early", "saved");
        let mut ctx = context();
        ctx.memory.enabled = true;
        let memory = |revision| {
            Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(revision),
                text: format!("reference {revision}"),
            })
        };
        ctx.memory.snapshot = memory(0);
        session.reload_memory(memory(1)).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let input = stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|i| (i, rx)) });
        let (owner, mut output) = ExchangeContext::open(
            snapshot(&session, 2),
            || None,
            || model.open(ctx.clone(), input.boxed()),
        );
        tx.send(BrainInput::Text("later".into())).unwrap();
        let records = [json!({"choices":[{"finish_reason":"stop","delta":{}}]})];
        let first_turn =
            async { while output.try_next().await.unwrap().unwrap() != BrainEvent::Finished {} };
        let ((), first) = tokio::join!(first_turn, reply(&listener, &records));
        assert!(first.to_string().contains("reference 1"));

        session.reload_memory(memory(2)).unwrap();
        let changed = snapshot(&session, 2);
        let rotation = EpochRotation {
            prompt_epoch: EpochId(1),
            connection_id: ConnectionId(1),
            reason: EpochRotationReason::MemoryReloaded,
        };
        tx.send(BrainInput::FlushEpoch {
            rotation,
            replacement: Arc::new(changed.handover.snapshot.clone()),
        })
        .unwrap();
        owner.send_replace(changed);
        assert!(matches!(
            output.try_next().await.unwrap(),
            Some(BrainEvent::EpochStarted { .. })
        ));
        assert_eq!(
            output.try_next().await.unwrap(),
            Some(BrainEvent::BarrierReady(rotation))
        );
        session.commit_turn(2, "later", "settled");
        let (_owner, output) = if interrupt {
            // Retire the stream before its grant. The same profile is now empty.
            drop(output);
            drop(owner);
            let mut cleared = memory(3).unwrap();
            cleared.text.clear();
            session.reload_memory(Some(cleared)).unwrap();
            ctx.memory.snapshot = session.memory.clone();
            let mut next = snapshot(&session, 3);
            next.response.exchange.exchange_id += 1;
            let input = stream::iter([BrainInput::Text("next".into())]);
            ExchangeContext::open(next, || None, || model.open(ctx, input.boxed()))
        } else {
            owner.send_replace(snapshot(&session, 3));
            tx.send(BrainInput::RotateEpoch(rotation)).unwrap();
            tx.send(BrainInput::Text("next".into())).unwrap();
            drop(tx);
            (owner, output)
        };
        let (events, second) =
            tokio::join!(output.try_collect::<Vec<_>>(), reply(&listener, &records));
        assert!(
            !events
                .unwrap()
                .contains(&BrainEvent::BarrierReady(rotation))
        );
        let prefix = second["messages"][0]["content"].as_str().unwrap();
        assert!(!second.to_string().contains("reference 1"));
        assert_eq!(prefix.contains("reference 2"), !interrupt);
        assert_eq!(prefix.matches("settled").count(), 1);
        assert_eq!(model.usage().rotations, 1);
    }

    #[tokio::test]
    async fn open_captures_owner_synchronously_and_uses_latest_projection_and_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        let input = stream::iter([BrainInput::Text("next".into())]).boxed();
        let (owner, output) = ExchangeContext::open(
            snapshot(&session, 1),
            || None,
            || model.open(context(), input),
        );
        assert!(ExchangeContext::current().is_none());
        session.commit_turn(1, "earlier", "saved");
        session.set_objective(2, "find files");
        session.pin(AnchorKind::Constraint, "stay local").unwrap();
        owner.send_replace(snapshot(&session, 2));
        let records = [
            json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
                {"id":"a","function":{"name":"inspect","arguments":"{}"}}
            ]}}]}),
        ];
        let (events, body) =
            tokio::join!(output.try_collect::<Vec<_>>(), reply(&listener, &records));
        let events = events.unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            r#"Session history: "user: earlier — assistant: saved""#
        );
        assert_eq!(body["messages"][1]["content"], "next");
        let live = body["messages"][2]["content"].as_str().unwrap();
        assert!(live.contains("find files") && live.contains("stay local"));
        assert!(!body.to_string().contains("12345"));
        assert!(
            matches!(events.last(), Some(BrainEvent::Update { envelope, .. }) if envelope.generation_id == 2)
        );
    }

    #[tokio::test]
    async fn finished_anthropic_result_stays_separate_from_the_next_user_message() {
        use crate::{control::Timings, desktop::Receipt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("anthropic", &listener), None).unwrap();
        let now = Instant::now();
        let input = stream::iter([
            BrainInput::Text("clear".into()),
            BrainInput::ToolResult {
                command_id: "a".into(),
                result: ResultMsg::Executed {
                    receipt: Receipt {
                        observation_id: 1,
                        started_at: now,
                        completed_at: now,
                    },
                    timings: Timings {
                        queued: Duration::ZERO,
                        grounding: None,
                        execution: Duration::ZERO,
                    },
                },
            },
            BrainInput::Text("next".into()),
            BrainInput::Text("again".into()),
        ]);
        let server = async {
            let stop = json!({"type":"message_stop"});
            let call = json!({"type":"content_block_start","content_block":{
                "type":"tool_use","id":"a","name":"clear","input":{"finish_on_success":true}
            }});
            reply(&listener, &[call, stop.clone()]).await;
            let second = reply(&listener, std::slice::from_ref(&stop)).await;
            let third = reply(&listener, &[stop]).await;
            (second, third)
        };
        let output = model.open(context(), input.boxed()).try_collect::<Vec<_>>();
        let (events, (second, third)) = tokio::join!(output, server);
        events.unwrap();
        let messages = second["messages"].as_array().unwrap();
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "a");
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 1);
        assert_eq!(messages[3]["content"], "next");
        assert_eq!(
            serde_json::to_vec(messages).unwrap(),
            serde_json::to_vec(&third["messages"].as_array().unwrap()[..4]).unwrap()
        );
        assert_eq!(second["tools"], third["tools"]);
        assert_eq!(model.usage().rotations, 0);
    }

    #[tokio::test]
    async fn responses_request_has_one_live_image_and_no_server_continuation() {
        let profile = serde_json::from_value(json!({
            "adapter":"openai-responses", "model":"test", "cache":{"cache_prompt":true}
        }))
        .unwrap();
        let client =
            brain::responses::Responses::new(&profile, None, MotorMode::Direct, Vision::default())
                .unwrap();
        let mut history = Transcript::default();
        let session = SessionContext::default();
        let handover = session.handover(CapabilityRole::Brain, ExecutionMode::Standard);
        history.epoch.install(
            &context(),
            Arc::new(handover.snapshot),
            SessionMemory::default(),
        );
        let mut turn = Turn {
            items: vec![client.codec.user("first")],
            image: Some("first-frame".into()),
            scene: Scene::default(),
            live: None,
            owner: None,
        };
        let body = |history: &Transcript, turn: &Turn| {
            let request = client.request(history, turn).unwrap().build().unwrap();
            serde_json::from_slice::<Value>(request.body().unwrap().as_bytes().unwrap()).unwrap()
        };
        let first = body(&history, &turn);
        assert_eq!(first["input"][0]["content"][1]["type"], "input_image");
        history.messages = turn.items;
        history
            .messages
            .push(json!({"type":"function_call","call_id":"a","name":"inspect","arguments":"{}"}));
        turn.items = vec![json!({"type":"function_call_output","call_id":"a","output":"ok"})];
        turn.image = Some("current-frame".into());
        let second = body(&history, &turn);
        assert_eq!(second["store"], false);
        assert_eq!(second["cache_prompt"], true);
        assert!(
            second.get("previous_response_id").is_none() && second.get("conversation").is_none()
        );
        assert_eq!(second["input"][2], turn.items[0]);
        assert_eq!(
            second["input"][3]["content"][0]["image_url"],
            "data:image/jpeg;base64,current-frame"
        );
        assert_eq!(second.to_string().matches("input_image").count(), 1);
        assert!(!second.to_string().contains("first-frame"));
    }

    #[tokio::test]
    async fn unverified_responses_endpoint_is_refused_before_upload() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-responses", &listener), None).unwrap();
        let input = stream::iter([BrainInput::Text("private".into())]).boxed();
        let mut output = model.open(context(), input);
        tokio::select! {
            _ = listener.accept() => panic!("connected before verifying store:false"),
            result = output.try_next() => assert!(matches!(
                result, Err(ModelError::Config(message)) if message.contains("store:false")
            )),
        }
    }
}
