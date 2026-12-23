//! One gateway with `/speech`, `/brain`, `/motor` and `/verify` under the profile
//! endpoint. Each HTTP POST or WebSocket message carries
//! `{session_id, generation_id, model, input}`. Brain requests include the
//! active `tools` on each POST or the first message of a WebSocket stream.
//! Responses are typed JSON events. HTTP streams text and audio as they
//! arrive. Tool updates are staged until a turn boundary or response end.
//! A WebSocket frame holds one event or an atomic array of calls.
//! WS clients half-close with input.type = "end", servers send "end" or close.
//! Verify returns a single serialized Verdict. PCM arrays use signed mono i16,
//! 16 kHz up and 24 kHz down. Images are base64 JPEGs with source geometry.
//!
//! A Brain can declare `{"type":"capabilities","lifecycle":{...}}` as its
//! first reply. Predeclare with `build_with_lifecycle` to install before
//! the first input. A gateway acknowledges `install_snapshot` with `installed`
//! (echoing epoch and context_revision), `drain` with `drained` (echoing the
//! retiring epoch), and an image with `frame_delivery` (echoing delivery).
//! These are separate records, never tool calls or implicit transport ACKs.

use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures::{StreamExt, TryStreamExt, future::BoxFuture, stream};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{
    Brain, BrainEvent, BrainInput, CapabilityRole, Check, Ctx, FrameDelivery, FrameRecipient,
    FrameView, Input, LifecycleAck, LifecycleCapabilities, LifecycleOperation, ModelBundle,
    ModelCapabilities, ModelError, Motor, MotorEvent, MotorGoal, MotorStatus, NoopDecider,
    OsPredicate, Output, Pcm, ProfileConfig, ResponseBinding, Speech, SpeechEvent, UsageScope,
    Verdict, Verify,
    brain::{
        EpochRotation, MotorMode, PromptEpoch, Usage, UsageMeter,
        history::{EpochId, EpochRotationReason, declarations_for_mode, guide_tool},
        media::{jpeg, tool_result},
        tools::{feedback, gateway_update, valid_point},
        transport::{Events, Recovery, Transport, invalid_response, output, receive, send},
    },
    exchange::{
        ExchangeContext, ExchangeSnapshot,
        bounded::{BoundedWire, Reports},
        usage::Billing,
    },
};
use crate::{
    config::EpochSnapshot,
    control::{Action, Envelope, ExecutionMode, PointingCue, Update},
    desktop::{Observation, ObservationRef, Rect},
    surface::frame::FrameSequence,
};

/// Totals exposed by Brain::usage span completed attempts and prompt epochs.
/// They never measure live context occupancy.
pub const USAGE_SCOPE: UsageScope = UsageScope::Cumulative;

enum Outbound {
    Message(Value),
    Flush(EpochRotation, Arc<EpochSnapshot>),
    Rotate(EpochRotation),
    Frame {
        image: Value,
        id: u64,
        revision: u64,
        binding: Option<ResponseBinding>,
        pointing: Option<(PromptEpoch, PointingCue)>,
    },
}

impl From<Value> for Outbound {
    fn from(value: Value) -> Self {
        Self::Message(value)
    }
}

/// Only one lifecycle request is outstanding on a stream. Keep the response
/// origin local, even when the gateway echoes the complete delivery receipt.
#[derive(Default)]
struct Lifecycle {
    capabilities: LifecycleCapabilities,
    received: bool,
    owner: Option<ExchangeContext>,
    response: Option<ResponseBinding>,
    interrupted: bool,
    epoch: Option<PromptEpoch>,
    pending: Option<LifecycleAck>,
    replacement: Option<(EpochRotation, Arc<EpochSnapshot>)>,
    mode: ExecutionMode,
    sequence: u64,
    offered: Option<(ResponseBinding, u64)>,
    clean: Option<(ResponseBinding, ObservationRef, u64)>,
}

fn epoch_id(epoch: PromptEpoch) -> Value {
    json!({"connection_id":epoch.connection_id, "prompt_epoch":epoch.prompt_epoch.0.to_string()})
}

impl Lifecycle {
    // An initial install may be negotiated in reply to the first input.
    // Complete only the provisional epoch on that same connection.
    fn resolve_opening_epoch(binding: &mut ResponseBinding, epoch: PromptEpoch) {
        if binding.exchange.prompt_epoch == EpochId(0)
            && binding.exchange.connection_id == epoch.connection_id
        {
            binding.exchange.prompt_epoch = epoch.prompt_epoch;
        }
    }

    fn generation(&self, ctx: &Ctx) -> u64 {
        self.response
            .as_ref()
            .map_or(ctx.generation_id, |binding| binding.origin.generation_id)
    }

    fn latest(&self, ctx: &Ctx) -> Result<Option<ExchangeSnapshot>, ModelError> {
        let Some(owner) = &self.owner else {
            return Ok(None);
        };
        let mut snapshot = owner.latest().ok_or(ModelError::Cancelled)?;
        // Owner initially opens a provisional epoch zero; publication of
        // EpochStarted can race the first observation on the same stream.
        if let Some(epoch) = self.epoch {
            Self::resolve_opening_epoch(&mut snapshot.response, epoch);
        }
        if snapshot.handover.role != CapabilityRole::Brain
            || snapshot.response.origin.session_id != ctx.session_id
            || (self.epoch.is_none() && snapshot.response.origin.generation_id != ctx.generation_id)
        {
            return Err(ModelError::Cancelled);
        }
        Ok(Some(snapshot))
    }

    fn install(&mut self, ctx: &Ctx) -> Result<Value, ModelError> {
        self.capabilities
            .require(LifecycleOperation::InstallSnapshot)?;
        let projection = self.latest(ctx)?;
        let handover = projection.as_ref().map(|p| &p.handover);
        let context_revision = handover.map_or(0, |h| h.context_revision);
        let opening = projection.as_ref().map(|p| p.response.exchange);
        let epoch = PromptEpoch {
            connection_id: opening.map_or(super::ConnectionId(1), |e| e.connection_id),
            prompt_epoch: match self.epoch {
                Some(old) => EpochId(old.prompt_epoch.0 + 1),
                None => EpochId(opening.map_or(1, |e| e.prompt_epoch.0.max(1))),
            },
        };
        let mut live = handover.map(|h| h.live.clone()).unwrap_or_default();
        let mut snapshot = match &self.replacement {
            Some((rotation, replacement)) => {
                let mut next = (**replacement).clone();
                // A memory reload replaces only durable data. The Owner's
                // latest fold already includes any commits made during drain.
                if rotation.reason == EpochRotationReason::SessionReset {
                    live = Default::default();
                } else if (next.summary.is_empty()
                    || rotation.reason == EpochRotationReason::MemoryReloaded)
                    && let Some(h) = handover
                {
                    next.summary.clone_from(&h.snapshot.summary);
                }
                next
            }
            None => match handover {
                Some(h) => h.snapshot.clone(),
                None => EpochSnapshot {
                    execution_mode: ctx.execution_mode,
                    anchors: Default::default(),
                    summary: String::new(),
                    memory: ctx.memory.snapshot.clone(),
                },
            },
        };
        check_memory(ctx, &snapshot)?;
        self.mode = ctx.execution_mode.max(snapshot.execution_mode);
        if !snapshot.anchors.entries().is_empty() {
            live.pins = std::mem::take(&mut snapshot.anchors);
        }
        let pins: Vec<_> = live
            .pins
            .entries()
            .iter()
            .map(|(kind, text)| json!({"kind":format!("{kind:?}"),"text":text}))
            .collect();
        let tasks: Vec<_> = live
            .tasks
            .iter()
            .map(|task| {
                json!({
                    "effect": task.effect, "dispatch": task.dispatch,
                    "verification": task.verification, "refusal": task.refusal,
                })
            })
            .collect();
        self.pending = Some(LifecycleAck::Installed {
            epoch,
            context_revision,
        });
        Ok(json!({
            "type":"install_snapshot", "epoch":epoch_id(epoch),
            "context_revision":context_revision.to_string(),
            "execution_mode":self.mode, "reference_prefix":snapshot.reference_prefix(),
            "live":{"objective":live.objective, "pins":pins, "tasks":tasks}
        }))
    }

    fn prepare(
        &mut self,
        ctx: &Ctx,
        input: Outbound,
        ready: bool,
    ) -> Result<Option<Value>, ModelError> {
        let message = match input {
            Outbound::Flush(rotation, replacement) => {
                self.capabilities
                    .require(LifecycleOperation::InstallSnapshot)?;
                self.capabilities.require(LifecycleOperation::Drain)?;
                if self.epoch != Some(rotation.epoch()) {
                    return Ok(None);
                }
                check_memory(ctx, &replacement)?;
                self.replacement = Some((rotation, replacement));
                self.drain(rotation)
            }
            Outbound::Rotate(grant) => {
                self.capabilities.require(LifecycleOperation::Drain)?;
                self.capabilities
                    .require(LifecycleOperation::InstallSnapshot)?;
                if !ready || !self.replacement.as_ref().is_some_and(|(r, _)| *r == grant) {
                    return Ok(None);
                }
                let install = self.install(ctx)?;
                // The matching drain and Owner grant retire the old epoch.
                // Its replacement becomes active only on the install ACK.
                self.epoch = None;
                install
            }
            Outbound::Frame {
                image,
                id,
                revision,
                binding,
                pointing,
            } => {
                // The Owner can change turns while JPEG encoding is in flight.
                if self.capabilities.frame_delivery
                    && let Some(mut before) = binding
                {
                    if let Some(epoch) = self.epoch {
                        Self::resolve_opening_epoch(&mut before, epoch);
                    }
                    if self.latest(ctx)?.is_none_or(|s| s.response != before) {
                        return Ok(None);
                    }
                }
                self.frame(ctx, image, id, revision, pointing)?
            }
            Outbound::Message(message) => {
                // Pin proposals to the input that opened this response. A
                // later Owner projection cannot authorize an earlier reply.
                if matches!(message["type"].as_str(), Some("text" | "audio")) {
                    self.response = self.latest(ctx)?.map(|s| s.response);
                }
                message
            }
        };
        Ok(Some(message))
    }

    fn drain(&mut self, rotation: EpochRotation) -> Value {
        self.pending = Some(LifecycleAck::Drained(rotation.epoch()));
        json!({"type":"drain","epoch":epoch_id(rotation.epoch())})
    }

    fn frame(
        &mut self,
        ctx: &Ctx,
        image: Value,
        id: u64,
        revision: u64,
        pointing: Option<(PromptEpoch, PointingCue)>,
    ) -> Result<Value, ModelError> {
        let mut input = json!({"type":"observation","scene_revision":revision});
        input["observation"] = image;
        if pointing.is_some() {
            self.capabilities.require(LifecycleOperation::Pointing)?;
        } else if self.capabilities == LifecycleCapabilities::default() {
            // Existing gateways accept ordinary images without receipts.
            return Ok(input);
        }
        self.capabilities
            .require(LifecycleOperation::FrameDelivery)?;
        let current = self.latest(ctx)?.ok_or_else(|| {
            ModelError::Config("Frame delivery requires an Owner exchange".into())
        })?;
        let binding = current.response;
        if self.epoch.is_some_and(|e| {
            e.connection_id != binding.exchange.connection_id
                || e.prompt_epoch != binding.exchange.prompt_epoch
        }) {
            return Err(ModelError::Cancelled);
        }
        let source = ObservationRef {
            surface_id: current.surface.surface_id,
            observation_id: id.try_into().map_err(|_| invalid_response())?,
        };
        let view = if let Some((epoch, cue)) = pointing {
            if self.epoch != Some(epoch)
                || cue.observation_id != id
                || !self
                    .clean
                    .as_ref()
                    .is_some_and(|(b, s, r)| b == &binding && *s == source && *r == revision)
            {
                return Err(ModelError::Cancelled);
            }
            input["type"] = json!("pointing");
            if cue.point.is_some() {
                FrameView::Decorated
            } else {
                FrameView::CleanPostPointing
            }
        } else {
            FrameView::Clean
        };
        self.sequence += 1;
        let delivery = FrameDelivery {
            recipient: FrameRecipient::Inference(binding.exchange),
            frame: FrameSequence {
                stream_generation: ctx.generation_id,
                sequence: self.sequence,
            },
            source,
            view,
            acknowledged_baseline: None,
        };
        input["delivery"] = json!(delivery);
        self.offered = Some((binding, revision));
        self.pending = Some(LifecycleAck::Delivered(delivery));
        Ok(input)
    }

    fn acknowledge(
        &mut self,
        ctx: &Ctx,
        value: &mut Value,
        usage: &UsageMeter,
    ) -> Result<Option<BrainEvent>, ModelError> {
        let event = match self.pending {
            Some(LifecycleAck::Installed {
                epoch,
                context_revision,
            }) if value["type"] == "installed"
                && value["epoch"] == epoch_id(epoch)
                && value["context_revision"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    == Some(context_revision) =>
            {
                if self.replacement.take().is_some() {
                    usage.record_rotation();
                } else if let Some(response) = &mut self.response {
                    Self::resolve_opening_epoch(response, epoch);
                }
                self.epoch = Some(epoch);
                Some(BrainEvent::EpochStarted {
                    connection_id: epoch.connection_id,
                    prompt_epoch: epoch.prompt_epoch,
                })
            }
            Some(LifecycleAck::Drained(epoch))
                if value["type"] == "drained" && value["epoch"] == epoch_id(epoch) =>
            {
                let (rotation, _) = self.replacement.as_ref().ok_or_else(invalid_response)?;
                self.clean = None;
                Some(BrainEvent::BarrierReady(*rotation))
            }
            Some(LifecycleAck::Delivered(offered)) if value["type"] == "frame_delivery" => {
                let ack: FrameDelivery = read(value["delivery"].take())?;
                if ack != offered {
                    return Ok(None);
                }
                let (binding, revision) = self.offered.take().ok_or_else(invalid_response)?;
                let current = self.latest(ctx)?.ok_or(ModelError::Cancelled)?;
                self.pending = None;
                if current.response != binding
                    || current.surface.surface_id != offered.source.surface_id
                {
                    return Ok(None);
                }
                let epoch = PromptEpoch {
                    connection_id: binding.exchange.connection_id,
                    prompt_epoch: binding.exchange.prompt_epoch,
                };
                if ack.view != FrameView::Decorated {
                    self.clean = Some((binding, ack.source, revision));
                }
                Some(BrainEvent::FrameReceipt {
                    epoch,
                    delivery: ack,
                })
            }
            _ if value["type"] == "frame_delivery" => return Ok(None),
            _ => return Err(invalid_response()),
        };
        self.pending = None;
        Ok(event)
    }

    fn check_ack(&self) -> Result<(), ModelError> {
        if self.pending.is_some() {
            return Err(ModelError::Protocol(
                "Missing gateway acknowledgement".into(),
            ));
        }
        Ok(())
    }
}

fn check_memory(ctx: &Ctx, snapshot: &EpochSnapshot) -> Result<(), ModelError> {
    if let Some(memory) = &snapshot.memory
        && (!ctx.memory.enabled || memory.profile != ctx.memory.profile)
    {
        return Err(ModelError::Config("Memory profile mismatch".into()));
    }
    Ok(())
}

struct GatewayStream<T> {
    lifecycle: Lifecycle,
    barrier: Option<T>,
    pending: VecDeque<Value>,
    recovery: Recovery,
    pending_retry: Option<Result<(), ModelError>>,
    suppress_next_finished: bool,
}

impl<T: Clone> GatewayStream<T> {
    async fn next(
        &mut self,
        ctx: &Ctx,
        inputs: &mut Input<Result<impl Into<Outbound>, ModelError>>,
        events: &Events<T>,
    ) -> Result<Option<Value>, ModelError> {
        loop {
            if self.lifecycle.capabilities.install_snapshot && self.lifecycle.epoch.is_none() {
                return self.lifecycle.install(ctx).map(Some);
            }
            // Work arriving between the ACK and the grant invalidates the
            // offer. Obtain a fresh drain ACK before offering it again.
            if let Some((rotation, _)) = self.lifecycle.replacement.as_ref()
                && self.barrier.is_none()
                && self.lifecycle.pending.is_none()
            {
                return Ok(Some(self.lifecycle.drain(*rotation)));
            }
            // Owner may still be playing audio or settling a tool when the
            // drain ACK arrives. Re-offer locally without another paid call.
            let item = if let Some(event) = &self.barrier {
                tokio::select! {
                    item = inputs.try_next() => item?,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                        events.emit(event.clone()).await?;
                        continue;
                    }
                }
            } else {
                inputs.try_next().await?
            };
            let Some(item) = item else { return Ok(None) };
            if let Some(message) =
                self.lifecycle
                    .prepare(ctx, item.into(), self.barrier.is_some())?
            {
                self.barrier = None;
                return Ok(Some(message));
            }
        }
    }

    fn before_send(&mut self, ctx: &Ctx, usage: &UsageMeter) -> Result<(), ModelError> {
        // Report exhaustion after delivering controls, before sending any feedback.
        let retry = self.pending_retry.take().transpose()?;
        ctx.check_budget()?;
        // A rejected batch can have several results, but only one retry.
        if retry.is_some() {
            usage.record_retry();
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Gateway {
    motor: MotorMode,
    blocks: bool,
    still: bool,
    billing: Billing,
    timeout_secs: Option<u64>,
    vision_max_edge: u32,
    verify_roi: Option<Rect>,
    transport: Transport,
    model: Option<String>,
    usage: UsageMeter,
    lifecycle: LifecycleCapabilities,
    pointing: Arc<AtomicBool>,
    reload: Arc<AtomicBool>,
}

/// All four trait objects share one authenticated client.
pub fn build(profile: &ProfileConfig, api_key: Option<&str>) -> Result<ModelBundle, ModelError> {
    build_with_lifecycle(profile, api_key, profile.lifecycle.unwrap_or_default())
}

/// Bind a gateway's explicit declaration. The endpoint scheme alone implies
/// neither a stateful context nor delivery receipts.
pub fn build_with_lifecycle(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    lifecycle: LifecycleCapabilities,
) -> Result<ModelBundle, ModelError> {
    let gateway = Gateway::build_with_lifecycle(profile, api_key, Billing::default(), lifecycle)?;
    Ok(ModelBundle {
        speech: gateway.clone(),
        brain: gateway.clone(),
        decider: Arc::new(NoopDecider),
        motor: gateway.clone(),
        verify: gateway,
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            brain_audio_output: true,
            brain_video: true,
            continuous_motor: true,
            visual_verification: true,
        },
    })
}

impl Gateway {
    pub(super) fn build_with_lifecycle(
        profile: &ProfileConfig,
        api_key: Option<&str>,
        billing: Billing,
        lifecycle: LifecycleCapabilities,
    ) -> Result<Arc<Self>, ModelError> {
        let endpoint = profile
            .endpoint
            .as_deref()
            .ok_or_else(|| ModelError::Config("The aggregate profile needs an endpoint".into()))?;
        let key = api_key
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| ModelError::Config("The aggregate profile needs an API key".into()))?;
        let transport =
            Transport::new(endpoint, Some(key), "authorization")?.with_http_headers(&billing);
        Ok(Arc::new(Gateway {
            motor: MotorMode::Unspecified,
            blocks: false,
            still: false,
            timeout_secs: profile.timeout_secs,
            vision_max_edge: billing
                .route()
                .and_then(|r| r.vision_max_edge)
                .or(profile.vision_max_edge)
                .unwrap_or(u32::MAX),
            billing,
            verify_roi: None,
            transport,
            model: profile.model.clone(),
            usage: UsageMeter::default(),
            lifecycle,
            pointing: Default::default(),
            reload: Default::default(),
        }))
    }

    pub(super) fn brain(&self, motor: MotorMode, blocks: bool) -> Arc<dyn Brain> {
        Arc::new(Self {
            motor,
            blocks,
            ..self.clone()
        })
    }

    pub(super) fn with_verify_roi(&self, verify_roi: Option<Rect>) -> Arc<Self> {
        Arc::new(Self {
            verify_roi,
            ..self.clone()
        })
    }

    fn exchange<T: Send + Sync + Clone + 'static, Batch>(
        &self,
        ctx: Ctx,
        role: CapabilityRole,
        mut inputs: Input<Result<impl Into<Outbound> + Send + 'static, ModelError>>,
        decode: impl Fn(&Ctx, Value, &mut GatewayStream<T>, &Gateway) -> Result<Batch, ModelError>
        + Send
        + Sync
        + 'static,
    ) -> Output<T>
    where
        Batch: IntoIterator<Item = T>,
        Batch::IntoIter: Send,
    {
        let mut client = self.clone();
        client.billing = self.billing.for_role(role);
        client.still = role == CapabilityRole::Brain && super::brain::still_enabled();
        let path = format!("/{}", role.as_str());
        let mut state = GatewayStream {
            lifecycle: Lifecycle {
                capabilities: if role == CapabilityRole::Brain {
                    self.lifecycle
                } else {
                    LifecycleCapabilities::default()
                },
                owner: (role == CapabilityRole::Brain)
                    .then(ExchangeContext::current)
                    .flatten(),
                mode: ctx.execution_mode,
                ..Default::default()
            },
            barrier: None,
            pending: VecDeque::new(),
            recovery: Recovery::default(),
            pending_retry: None,
            suppress_next_finished: false,
        };
        output(ctx.clone(), move |events| async move {
            let tools = |mode| {
                Value::Array(declarations_for_mode(
                    client.motor,
                    mode,
                    client.blocks,
                    client.still,
                ))
            };
            let mut declarations =
                (role == CapabilityRole::Brain).then(|| tools(ctx.execution_mode));
            let mut request = |input: Value, lifecycle: &Lifecycle| {
                if input["type"] == "install_snapshot" {
                    declarations = Some(tools(lifecycle.mode));
                }
                if role == CapabilityRole::Brain
                    && matches!(input["type"].as_str(), Some("observation" | "pointing"))
                {
                    client.usage.record_image();
                }
                let mut message = json!({
                    "session_id": ctx.session_id, "generation_id":lifecycle.generation(&ctx),
                    "model":client.model, "input":input
                });
                let tools = if client.transport.websocket() {
                    declarations.take()
                } else {
                    declarations.clone()
                };
                if let Some(tools) = tools {
                    message["tools"] = tools;
                }
                message
            };
            // A brain "finished" closes one turn. The gateway can still have
            // more turns queued after the client has finished sending input.
            let meter = (role == CapabilityRole::Brain).then_some(&client.usage);
            let deliver =
                async |value: Value, state: &mut GatewayStream<T>| -> Result<bool, ModelError> {
                    if value["type"] == "end" {
                        state.lifecycle.check_ack()?;
                        return Ok(true);
                    }
                    let finished = role == CapabilityRole::Motor && value["type"] == "finished";
                    // Decode the complete response before handing off even the first call.
                    let batch = decode(&ctx, value, state, &client)?;
                    for event in batch {
                        events.emit(event).await?;
                    }
                    // The gateway has no response IDs. Close WebSocket and Owner-managed
                    // streams on interruption so a replacement exchange starts clean.
                    Ok(finished
                        || (state.lifecycle.interrupted
                            && (client.transport.websocket() || state.lifecycle.owner.is_some())))
                };
            if !client.transport.websocket() {
                loop {
                    let input = match state.pending.pop_front() {
                        Some(feedback) => feedback,
                        None if state.lifecycle.interrupted => return Ok(()),
                        None => match state.next(&ctx, &mut inputs, &events).await? {
                            Some(message) => message,
                            None => return Ok(()),
                        },
                    };
                    if role == CapabilityRole::Brain {
                        state.before_send(&ctx, &client.usage)?;
                    }
                    let mut records = BoundedWire::start(
                        &ctx,
                        &client.billing,
                        client.timeout_secs,
                        Reports::Gateway(meter),
                        || {
                            client
                                .transport
                                .post(&path)
                                .json(&request(input, &state.lifecycle))
                        },
                    )
                    .await
                    .map_err(|e| e.error)?;
                    let mut updates = Vec::new();
                    let mut rejected = false;
                    'records: while let Some(mut value) =
                        records.next().await.map_err(|e| e.error)?
                    {
                        if rejected {
                            // The rest of this turn can still stop or withdraw earlier work.
                            let items = match value {
                                Value::Array(items) => items,
                                item => vec![item],
                            };
                            for item in items {
                                match item["type"].as_str() {
                                    Some("finished" | "end") => break 'records,
                                    Some("interrupted" | "tool_withdrawn") => {}
                                    Some("update") if emergency(&item["update"]) => {}
                                    _ => continue,
                                }
                                if deliver(item, &mut state).await? && state.pending.is_empty() {
                                    return Ok(());
                                }
                            }
                            continue;
                        }
                        if role == CapabilityRole::Brain {
                            if let Value::Array(items) = &mut value
                                && !updates.is_empty()
                            {
                                if items.is_empty() {
                                    return Err(invalid_response());
                                }
                                // The explicit batch closes the preceding run of single calls.
                                updates.append(items);
                                *items = std::mem::take(&mut updates);
                            }
                            match value["type"].as_str() {
                                Some("update") if !emergency(&value["update"]) => {
                                    if !state.lifecycle.interrupted {
                                        updates.push(value);
                                    }
                                    continue;
                                }
                                Some("interrupted") => updates.clear(),
                                // Flush earlier calls before a control, even on an open stream.
                                Some("update" | "tool_withdrawn" | "finished" | "end")
                                    if !updates.is_empty() =>
                                {
                                    deliver(Value::Array(std::mem::take(&mut updates)), &mut state)
                                        .await?;
                                    // Never suppress a stop, cancellation or withdrawal.
                                    if !state.pending.is_empty()
                                        && matches!(
                                            value["type"].as_str(),
                                            Some("finished" | "end")
                                        )
                                    {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        if deliver(value, &mut state).await? && state.pending.is_empty() {
                            return Ok(());
                        }
                        if !state.pending.is_empty() {
                            rejected = true;
                            updates.clear();
                        }
                    }
                    if !updates.is_empty() {
                        deliver(Value::Array(updates), &mut state).await?;
                    }
                    state.lifecycle.check_ack()?;
                }
            }

            let mut socket = client.transport.connect(&path).await?;
            let mut sending = true;
            loop {
                tokio::select! {
                    input = state.next(&ctx, &mut inputs, &events), if sending && state.lifecycle.pending.is_none() => {
                        let input = input?.unwrap_or_else(|| {
                            sending = false;
                            json!({"type":"end"})
                        });
                        if input["type"] != "end" {
                            client.billing.reserve()?;
                            ctx.check_budget()?;
                        }
                        send(&mut socket, request(input, &state.lifecycle)).await?;
                    }
                    message = receive(&mut socket) => {
                        let Some(value) = message? else {return state.lifecycle.check_ack()};
                        client.billing.gateway_usage(meter,&value);
                        let done = deliver(value, &mut state).await?;
                        if done {
                            // Report exhausted retries after controls, without
                            // starting a correction on the retired socket.
                            state.pending_retry.take().transpose()?;
                            return Ok(());
                        }
                        // A rejected Live batch can have a separate turn marker.
                        if !state.pending.is_empty() {
                            state.suppress_next_finished = true;
                        }
                        while let Some(feedback) = state.pending.pop_front() {
                            state.before_send(&ctx, &client.usage)?;
                            client.billing.reserve()?;
                            send(&mut socket, request(feedback, &state.lifecycle)).await?;
                        }
                    }
                }
            }
        })
    }
}

// Only decide when to flush here. The decoder still validates the full update.
fn emergency(update: &Value) -> bool {
    update.get("cancelled").is_some() || update["ready"] == "stop"
}

fn read<T: DeserializeOwned>(value: Value) -> Result<T, ModelError> {
    serde_json::from_value(value).map_err(|_| invalid_response())
}

async fn observation(o: Observation, edge: u32) -> Result<Value, ModelError> {
    let image = jpeg(o.frame, edge).await?;
    Ok(json!({
        "observation_id":o.observation_id, "bounds":o.bounds, "monitors":o.monitors,
        "active_window":o.active_window, "pointer":o.pointer, "jpeg":image
    }))
}

impl Speech for Gateway {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        crate::models::speech::capture(ctx, pcm, false, |ctx, pcm, _| {
            let inputs = pcm.map(|pcm| Ok(json!({"type":"audio","pcm":pcm}))).boxed();
            self.exchange(ctx, CapabilityRole::Speech, inputs, |_, mut value, _, _| {
                Ok([match value["type"].as_str() {
                    Some("partial") => SpeechEvent::Partial(read(value["text"].take())?),
                    Some("final") => SpeechEvent::Final(read(value["text"].take())?),
                    Some("audio") => SpeechEvent::Audio(read(value["pcm"].take())?),
                    Some("speech_started") => SpeechEvent::SpeechStarted,
                    Some("speech_ended") => SpeechEvent::SpeechEnded,
                    _ => return Err(invalid_response()),
                }])
            })
        })
    }
}

async fn brain_input(
    item: BrainInput,
    edge: u32,
    owner: Option<ExchangeContext>,
) -> Result<Outbound, ModelError> {
    let (mut frame, revision, pointing) = match item {
        BrainInput::FlushEpoch {
            rotation,
            replacement,
        } => return Ok(Outbound::Flush(rotation, replacement)),
        BrainInput::RotateEpoch(grant) => return Ok(Outbound::Rotate(grant)),
        BrainInput::Text(text) => return Ok(json!({"type":"text","text":text}).into()),
        BrainInput::Audio(pcm) => return Ok(json!({"type":"audio","pcm":pcm}).into()),
        BrainInput::ToolResult { command_id, result } => {
            return Ok(response(command_id, tool_result(result)).into());
        }
        BrainInput::Observation {
            observation,
            scene_revision,
        } => (observation, scene_revision, None),
        BrainInput::Pointing {
            epoch,
            observation,
            scene_revision,
            cue,
        } => (observation, scene_revision, Some((epoch, cue))),
    };
    let binding = owner.and_then(|o| o.latest()).map(|s| s.response);
    if let Some(point) = pointing.and_then(|(_, cue)| cue.point) {
        // Mark a derived raster only. Clear sends the original bytes again.
        let (width, height) = frame.frame.dimensions();
        let (cx, cy) = point
            .to_pixel(Rect {
                x: 0,
                y: 0,
                width,
                height,
            })
            .map_err(|_| invalid_response())?;
        let pixels = Arc::make_mut(&mut frame.frame);
        for dy in -12..=12 {
            for dx in -12..=12 {
                let color = match dx * dx + dy * dy {
                    0..=4 | 81..=121 => [255, 57, 56, 255],
                    64..=80 | 122..=144 => [255; 4],
                    _ => continue,
                };
                if let Some(pixel) =
                    pixels.get_pixel_mut_checked((cx + dx) as u32, (cy + dy) as u32)
                {
                    *pixel = image::Rgba(color);
                }
            }
        }
    }
    Ok(Outbound::Frame {
        id: frame.observation_id,
        image: observation(frame, edge).await?,
        revision,
        binding,
        pointing,
    })
}

impl Brain for Gateway {
    fn check_memory_reload(&self) -> Result<(), ModelError> {
        if self.reload.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.lifecycle
            .require(LifecycleOperation::InstallSnapshot)?;
        self.lifecycle.require(LifecycleOperation::Drain)
    }

    fn supports_pointing(&self) -> bool {
        (self.lifecycle.frame_delivery && self.lifecycle.pointing)
            || self.pointing.load(Ordering::Relaxed)
    }

    fn usage(&self) -> Usage {
        self.usage.snapshot()
    }

    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let edge = self.vision_max_edge;
        self.pointing.store(false, Ordering::Relaxed);
        self.reload.store(false, Ordering::Relaxed);
        let owner = ExchangeContext::current();
        let inputs = input
            .then(move |item| brain_input(item, edge, owner.clone()))
            .boxed();
        self.exchange(
            ctx,
            CapabilityRole::Brain,
            inputs,
            |ctx, value, state, client| state.brain_reply(ctx, client, value),
        )
    }
}

impl GatewayStream<BrainEvent> {
    fn brain_reply(
        &mut self,
        ctx: &Ctx,
        gateway: &Gateway,
        mut value: Value,
    ) -> Result<Vec<BrainEvent>, ModelError> {
        let lifecycle = &mut self.lifecycle;
        // An interruption retires the entire standalone HTTP array, even
        // when the rejected call precedes it. Keep validating controls.
        let interrupted_batch = lifecycle.owner.is_none()
            && !gateway.transport.websocket()
            && value
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["type"] == "interrupted"));
        if interrupted_batch {
            self.pending.clear();
            self.pending_retry = None;
        }
        if lifecycle.interrupted || interrupted_batch {
            let keep = |record: &Value| match record["type"].as_str() {
                Some("interrupted" | "tool_withdrawn" | "finished") => true,
                Some("update") => emergency(&record["update"]),
                _ => false,
            };
            if let Value::Array(items) = &mut value {
                items.retain(keep);
                if items.is_empty() {
                    return Ok(Vec::new());
                }
            } else if !keep(&value) {
                return Ok(Vec::new());
            }
        }
        let first = !std::mem::replace(&mut lifecycle.received, true);
        if first && value["type"] == "capabilities" {
            let declared: LifecycleCapabilities = read(value["lifecycle"].take())?;
            for operation in [
                LifecycleOperation::InstallSnapshot,
                LifecycleOperation::Drain,
                LifecycleOperation::FrameDelivery,
                LifecycleOperation::Pointing,
            ] {
                if lifecycle.capabilities.require(operation).is_ok() {
                    declared.require(operation)?;
                }
            }
            lifecycle.capabilities = declared;
            gateway.reload.store(
                declared.install_snapshot && declared.drain,
                Ordering::Relaxed,
            );
            gateway.pointing.store(
                declared.pointing && declared.frame_delivery,
                Ordering::Relaxed,
            );
            return Ok(Vec::new());
        }
        if value["type"] == "unsupported" {
            return Err(ModelError::Unsupported(read(value["operation"].take())?));
        }
        if matches!(
            value["type"].as_str(),
            Some("installed" | "drained" | "frame_delivery")
        ) {
            let event = self
                .lifecycle
                .acknowledge(ctx, &mut value, &gateway.usage)?;
            match event {
                Some(BrainEvent::BarrierReady(_)) => self.barrier = event.clone(),
                Some(delivered @ BrainEvent::FrameReceipt { epoch, .. })
                    if self.lifecycle.epoch.is_none() =>
                {
                    self.lifecycle.epoch = Some(epoch);
                    return Ok(vec![
                        BrainEvent::EpochStarted {
                            connection_id: epoch.connection_id,
                            prompt_epoch: epoch.prompt_epoch,
                        },
                        delivered,
                    ]);
                }
                _ => {}
            }
            return Ok(event.into_iter().collect());
        }
        if matches!(lifecycle.pending, Some(LifecycleAck::Installed { .. })) {
            return Err(invalid_response());
        }
        let mut batch = brain_batch(ctx, gateway, value, self)?;
        if !batch.is_empty() || !self.pending.is_empty() {
            self.barrier = None;
        }
        if self.lifecycle.interrupted || batch.contains(&BrainEvent::Interrupted) {
            // An interrupted batch or trailing HTTP records cannot supply new
            // proposals for a replacement response.
            let already = self.lifecycle.interrupted;
            self.lifecycle.interrupted = true;
            batch.retain(|event| {
                brain_control(event) || (already && matches!(event, BrainEvent::Finished))
            });
            if gateway.transport.websocket() || self.lifecycle.owner.is_some() {
                self.pending.clear();
            }
        }
        Ok(batch)
    }
}

fn brain_control(event: &BrainEvent) -> bool {
    matches!(
        event,
        BrainEvent::ToolWithdrawn { .. }
            | BrainEvent::Interrupted
            | BrainEvent::Update {
                update: Update::Ready(Action::Stop) | Update::Cancelled(_),
                ..
            }
    )
}

fn response(command_id: String, result: Value) -> Value {
    json!({"type":"tool_result","command_id":command_id,"result":result})
}

// A gateway wraps tools in externally tagged actions. Stop remains an
// emergency control, even when it is absent from the declared tools.
fn guide_allows(update: &Value) -> bool {
    match &update["ready"] {
        Value::Object(action) => action.keys().all(|name| guide_tool(name)),
        Value::String(name) => name == "stop" || guide_tool(name),
        _ => update.get("semantic_action").is_none() && update.get("block").is_none(),
    }
}

fn brain_batch(
    ctx: &Ctx,
    gateway: &Gateway,
    value: Value,
    corrections: &mut GatewayStream<BrainEvent>,
) -> Result<Vec<BrainEvent>, ModelError> {
    let (motor, blocks, still) = (gateway.motor, gateway.blocks, gateway.still);
    let batch = match value {
        Value::Array(events) if events.is_empty() => return Err(invalid_response()),
        Value::Array(events) => events,
        event => vec![event],
    };
    let mut commands = HashSet::new();
    let mut staged = Vec::with_capacity(batch.len());
    let mut calls = Vec::new();
    for mut value in batch {
        if corrections.suppress_next_finished {
            if value["type"] == "finished" {
                corrections.suppress_next_finished = false;
                continue;
            }
            if value["type"] != "tool_withdrawn" {
                corrections.suppress_next_finished = false;
            }
        }
        let event = match value["type"].as_str() {
            Some("text_delta") => BrainEvent::TextDelta(read(value["text"].take())?),
            Some("audio") => BrainEvent::Audio(read(value["pcm"].take())?),
            Some("interrupted") => BrainEvent::Interrupted,
            Some("tool_withdrawn") => BrainEvent::ToolWithdrawn {
                command_id: read(value["command_id"].take())?,
                turn_id: read(value["turn_id"].take())?,
            },
            Some("finished") => BrainEvent::Finished,
            Some("update") => {
                let envelope: Envelope = read(value["envelope"].take())?;
                let lifecycle = &corrections.lifecycle;
                if let Some(current) = lifecycle.latest(ctx)?
                    && (lifecycle.response.as_ref() != Some(&current.response)
                        || envelope.generation_id != current.response.origin.generation_id)
                {
                    continue;
                }
                if envelope.session_id != ctx.session_id
                    || envelope.generation_id != lifecycle.generation(ctx)
                {
                    return Err(ModelError::Protocol("Mismatched gateway generation".into()));
                }
                let update = value["update"].take();
                let mode = corrections.lifecycle.mode;
                let guide = mode == ExecutionMode::Guide && !guide_allows(&update);
                let restricted = guide || (!blocks && update.get("block").is_some());
                let result = if let Some(args) = update.get("save_screenshot") {
                    if update.as_object().is_some_and(|obj| obj.len() == 1)
                        && super::brain::history::tool_allowed(
                            "save_screenshot",
                            mode,
                            blocks,
                            still,
                        )
                    {
                        super::brain::tools::checked(motor, "save_screenshot", args.clone(), false)
                            .map(|(u, _)| u)
                    } else {
                        Err(
                            ModelError::Protocol(crate::control::STILL_EXPORT_UNAVAILABLE.into())
                                .into(),
                        )
                    }
                } else if restricted {
                    let reason = if guide {
                        "Guide permits inspection and annotations only"
                    } else {
                        "Action blocks are disabled"
                    };
                    Err(ModelError::Protocol(reason.into()).into())
                } else {
                    gateway_update(motor, update)
                };
                if !matches!(
                    result,
                    Ok(Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_))
                ) {
                    let id = &envelope.command_id;
                    if id.trim().is_empty() || !commands.insert(id.clone()) {
                        return Err(ModelError::Protocol(
                            "Missing or duplicate gateway tool id".into(),
                        ));
                    }
                    if let Err(failure) = result {
                        if !restricted && !failure.is_target_mismatch() {
                            return Err(failure.error);
                        }
                        calls.push((envelope.command_id, Err(failure)));
                        continue;
                    }
                    if !matches!(result, Ok(Update::Ready(Action::Stop))) {
                        calls.push((id.clone(), Ok(())));
                    }
                }
                BrainEvent::Update {
                    envelope,
                    update: result.map_err(|failure| failure.error)?,
                }
            }
            _ => return Err(invalid_response()),
        };
        staged.push(event);
    }
    if calls.iter().any(|(_, result)| result.is_err()) {
        // Only ordinary calls are rejected as a batch.
        let mut rejection = None;
        for (id, result) in calls {
            corrections
                .pending
                .push_back(response(id, feedback(&result)));
            if let Err(failure) = result {
                rejection = Some(failure.error);
            }
        }
        corrections.pending_retry = Some(corrections.recovery.retry(rejection.unwrap()));
        // Validated controls may still need to stop work from an earlier turn.
        staged.retain(brain_control);
        return Ok(staged);
    }
    // A corrected turn can end with a text answer instead of a tool call.
    if !calls.is_empty()
        || staged
            .iter()
            .any(|event| matches!(event, BrainEvent::Finished | BrainEvent::Interrupted))
    {
        corrections.recovery = Recovery::default();
    }
    Ok(staged)
}

impl Motor for Gateway {
    fn run(
        &self,
        ctx: Ctx,
        goal: MotorGoal,
        observations: Input<Observation>,
    ) -> Output<MotorEvent> {
        let edge = self.vision_max_edge;
        let inputs = observations
            .then(move |o| {
                let goal = goal.clone();
                async move { Ok(json!({"goal":goal,"observation":observation(o, edge).await?})) }
            })
            .boxed();
        self.exchange(ctx, CapabilityRole::Motor, inputs, |_, mut value, _, _| {
            let event = match value["type"].as_str() {
                Some("target") => MotorEvent::Target {
                    observation_id: read(value["observation_id"].take())?,
                    point: read(value["point"].take())?,
                    bounds: read(value["bounds"].take())?,
                },
                Some("samples") => MotorEvent::Samples {
                    observation_id: read(value["observation_id"].take())?,
                    timed_pointer_states: read(value["timed_pointer_states"].take())?,
                },
                Some("finished") => MotorEvent::Finished {
                    status: match value["status"].as_str() {
                        Some("completed") => MotorStatus::Completed,
                        Some("cancelled") => MotorStatus::Cancelled,
                        Some("target_not_found") => MotorStatus::TargetNotFound,
                        _ => return Err(invalid_response()),
                    },
                },
                _ => return Err(invalid_response()),
            };
            match &event {
                MotorEvent::Target { point, .. } if !valid_point(*point) => {
                    return Err(invalid_response());
                }
                MotorEvent::Samples {
                    timed_pointer_states,
                    ..
                } if timed_pointer_states
                    .iter()
                    .any(|s| !valid_point(s.state.point)) =>
                {
                    return Err(invalid_response());
                }
                _ => {}
            }
            Ok([event])
        })
    }
}

impl Verify for Gateway {
    fn assess(&self, ctx: Ctx, check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        let client = self.clone();
        let roi = self.verify_roi;
        let edge = self.vision_max_edge;
        Box::pin(async move {
            if roi.is_some() || check.target_roi.is_some() {
                let local = super::motor::cancellable(&ctx, async {
                    Ok(super::verify::evaluate(&check, roi))
                })
                .await?;
                if !matches!(local, Verdict::Uncertain { .. }) {
                    return Ok(local);
                }
            }
            let inputs = stream::once(async move {
                let mut input = json!({
                    "before": observation(check.before, edge).await?,
                    "after": observation(check.after, edge).await?,
                    "expected_effect": check.expected_effect,
                    "stop_condition": check.stop_condition
                });
                if let Some(roi) = roi.or(check.target_roi) {
                    input["target_roi"] = json!(roi);
                }
                match check.predicate {
                    Some(OsPredicate::FocusChanged) => {
                        input["predicate"] = json!({"type":"focus_changed"})
                    }
                    Some(OsPredicate::WindowTitleContains(text)) => {
                        input["predicate"] = json!({"type":"window_title_contains", "text":text});
                    }
                    Some(OsPredicate::ClipboardMatches { .. }) | None => {}
                }
                Ok(input)
            })
            .boxed();
            let mut responses =
                client.exchange(ctx, CapabilityRole::Verify, inputs, |_, mut v, _, _| {
                    // Usage has already settled. The externally tagged Verdict has one key.
                    if let Some(fields) = v.as_object_mut() {
                        fields.remove("usage");
                    }
                    Ok([read(v)?])
                });
            responses.try_next().await?.ok_or_else(invalid_response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        context::SessionContext,
        control::{ExecutionEpoch, ProposalOrigin},
        desktop::NormPoint,
        models::{ConnectionId, ExchangeRef, brain::history::AnchorKind},
        surface::SurfaceBindingRef,
    };
    use futures::SinkExt;
    use std::time::Duration;
    use tokio::{net::TcpListener, time::Instant};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    fn context(mode: ExecutionMode) -> Ctx {
        Ctx {
            budget: None,
            execution_mode: mode,
            command_origin: None,
            memory: Default::default(),
            session_id: "test".into(),
            generation_id: 7,
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation_token: Default::default(),
        }
    }

    async fn grounded_gateway(mode: ExecutionMode) -> (TcpListener, Ctx, Arc<dyn Brain>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile: ProfileConfig = toml::from_str("adapter='aggregate'").unwrap();
        profile.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
        let brain = Gateway::build_with_lifecycle(
            &profile,
            Some("test"),
            Billing::default(),
            Default::default(),
        )
        .unwrap()
        .brain(MotorMode::Grounded, false);
        (listener, context(mode), brain)
    }

    const CAPABLE: LifecycleCapabilities = LifecycleCapabilities {
        install_snapshot: true,
        drain: true,
        frame_delivery: true,
        pointing: true,
    };
    const ROTATION: EpochRotation = EpochRotation {
        connection_id: ConnectionId(3),
        prompt_epoch: EpochId(1),
        reason: EpochRotationReason::MemoryReloaded,
    };

    fn projection(context: &SessionContext) -> ExchangeSnapshot {
        ExchangeSnapshot {
            handover: Arc::new(context.handover(CapabilityRole::Brain, ExecutionMode::Standard)),
            response: ResponseBinding {
                exchange: ExchangeRef {
                    connection_id: ROTATION.connection_id,
                    prompt_epoch: ROTATION.prompt_epoch,
                    stream_turn: 4,
                    exchange_id: 5,
                },
                origin: ProposalOrigin {
                    session_id: "test".into(),
                    epoch: ExecutionEpoch(99),
                    generation_id: 7,
                    turn_id: 42,
                },
            },
            surface: SurfaceBindingRef {
                surface_id: 8,
                binding_generation: 9,
            },
            deadline: None,
            playback: None,
            playback_precision: Default::default(),
            tool: None,
        }
    }

    async fn capable_gateway() -> (TcpListener, Arc<dyn Brain>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile: ProfileConfig = toml::from_str("adapter='aggregate'").unwrap();
        profile.endpoint = Some(format!("ws://{}", listener.local_addr().unwrap()));
        let brain = build_with_lifecycle(&profile, Some("test"), CAPABLE)
            .unwrap()
            .brain;
        (listener, brain)
    }

    type TestSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn request(ws: &mut TestSocket) -> Value {
        let frame = ws.next().await.unwrap().unwrap();
        let mut message: Value = serde_json::from_slice(&frame.into_data()).unwrap();
        message["input"].take()
    }

    async fn reply(ws: &mut TestSocket, event: Value) {
        ws.send(Message::text(event.to_string())).await.unwrap();
    }

    fn installed(request: &Value) -> Value {
        assert_eq!(request["type"], "install_snapshot");
        json!({"type":"installed","epoch":request["epoch"],"context_revision":request["context_revision"]})
    }

    fn started(n: u64) -> BrainEvent {
        BrainEvent::EpochStarted {
            connection_id: ROTATION.connection_id,
            prompt_epoch: EpochId(n),
        }
    }

    fn open_projected(
        brain: &dyn Brain,
        state: &SessionContext,
        inputs: Input<BrainInput>,
    ) -> (
        tokio::sync::watch::Sender<ExchangeSnapshot>,
        Output<BrainEvent>,
    ) {
        ExchangeContext::open(
            projection(state),
            || None,
            || brain.open(context(ExecutionMode::Standard), inputs),
        )
    }

    #[tokio::test]
    async fn snapshot_rotation_requires_drain_ack_and_a_current_owner_grant() {
        let (listener, brain) = capable_gateway().await;
        let mut state = SessionContext::default();
        state.commit_turn(1, "original", "");
        state.pin(AnchorKind::Fact, "pinned").unwrap();
        let replacement = Arc::new(projection(&state).handover.snapshot.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let inputs = stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed();
        let (owner, mut events) = open_projected(&*brain, &state, inputs);
        let client = async {
            let mut event = async || events.try_next().await.unwrap();
            assert_eq!(event().await, Some(started(1)));
            tx.send(BrainInput::FlushEpoch {
                rotation: ROTATION,
                replacement,
            })
            .unwrap();
            assert_eq!(event().await, Some(BrainEvent::BarrierReady(ROTATION)));
            // A busy Owner misses the first offer. No second paid drain.
            assert_eq!(event().await, Some(BrainEvent::BarrierReady(ROTATION)));
            tx.send(BrainInput::Text("new work".into())).unwrap();
            assert_eq!(event().await, Some(BrainEvent::Finished));
            assert_eq!(event().await, Some(BrainEvent::BarrierReady(ROTATION)));
            let stale = EpochRotation {
                connection_id: ConnectionId(4),
                ..ROTATION
            };
            tx.send(BrainInput::RotateEpoch(stale)).unwrap();
            tx.send(BrainInput::RotateEpoch(ROTATION)).unwrap();
            assert_eq!(event().await, Some(started(2)));
            drop(tx);
            assert_eq!(event().await, None);
        };
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            let first = request(&mut ws).await;
            assert_eq!(first["epoch"], epoch_id(ROTATION.epoch()));
            assert_eq!(first["context_revision"], "2");
            assert_eq!(
                first["reference_prefix"],
                r#"Session history: "user: original""#
            );
            assert_eq!(first["live"]["pins"][0]["text"], "pinned");
            assert!(!first.to_string().contains("turn_id"));
            reply(&mut ws, installed(&first)).await;
            let drain = json!({"type":"drain","epoch":first["epoch"]});
            let drained = json!({"type":"drained","epoch":first["epoch"]});
            assert_eq!(request(&mut ws).await, drain);
            reply(&mut ws, drained.clone()).await;
            assert_eq!(request(&mut ws).await["text"], "new work");
            reply(&mut ws, json!({"type":"finished"})).await;
            assert_eq!(request(&mut ws).await, drain);
            state.commit_turn(2, "late", "");
            owner.send(projection(&state)).unwrap();
            reply(&mut ws, drained).await;
            let next = request(&mut ws).await;
            assert_eq!(next["epoch"]["prompt_epoch"], "2");
            assert_eq!(next["context_revision"], "3");
            let prefix = next["reference_prefix"].as_str().unwrap();
            assert_eq!(prefix.matches("user: late").count(), 1);
            reply(&mut ws, installed(&next)).await;
            assert_eq!(request(&mut ws).await["type"], "end");
            reply(&mut ws, json!({"type":"end","usage":{"output_tokens":2}})).await;
        };
        tokio::join!(client, server);
        assert_eq!(brain.usage().rotations, 1);
        assert_eq!(brain.usage().output_tokens, 2);
    }

    #[test]
    fn wrong_revision_and_foreign_drain_cannot_advance_the_epoch() {
        let ctx = context(ExecutionMode::Standard);
        let usage = UsageMeter::default();
        let mut state = Lifecycle {
            capabilities: CAPABLE,
            ..Default::default()
        };
        let initial = state.install(&ctx).unwrap();
        let mut bad = installed(&initial);
        bad["context_revision"] = json!("10");
        assert!(state.acknowledge(&ctx, &mut bad, &usage).is_err());
        assert_eq!(state.epoch, None);
        state
            .acknowledge(&ctx, &mut installed(&initial), &usage)
            .unwrap();
        let epoch = state.epoch.unwrap();
        let rotation = EpochRotation {
            connection_id: epoch.connection_id,
            ..ROTATION
        };
        let snapshot = projection(&SessionContext::default())
            .handover
            .snapshot
            .clone();
        state
            .prepare(&ctx, Outbound::Flush(rotation, Arc::new(snapshot)), false)
            .unwrap();
        let mut foreign = json!({"type":"drained","epoch":epoch_id(ROTATION.epoch())});
        assert!(state.acknowledge(&ctx, &mut foreign, &usage).is_err());
        assert_eq!(state.epoch, Some(epoch));
        assert_eq!(state.pending, Some(LifecycleAck::Drained(epoch)));
        assert_eq!(usage.snapshot().rotations, 0);
    }

    fn screen() -> Observation {
        Observation {
            observation_id: 17,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 32,
                height: 32,
            },
            frame: Arc::new(image::RgbaImage::new(32, 32)),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    fn pointing(observation: Observation, point: Option<NormPoint>) -> BrainInput {
        BrainInput::Pointing {
            epoch: ROTATION.epoch(),
            observation,
            scene_revision: 6,
            cue: PointingCue {
                observation_id: 17,
                point,
            },
        }
    }

    #[tokio::test]
    async fn frame_receipts_distinguish_marked_and_clean_replacement_views() {
        let (listener, brain) = capable_gateway().await;
        assert!(brain.supports_pointing());
        let state = SessionContext::default();
        let recipient = FrameRecipient::Inference(projection(&state).response.exchange);
        let source = screen();
        let inputs = stream::iter([
            BrainInput::Observation {
                observation: source.clone(),
                scene_revision: 6,
            },
            pointing(source.clone(), Some(NormPoint { x: 0.5, y: 0.5 })),
            pointing(source, None),
        ]);
        let (_owner, events) = open_projected(&*brain, &state, inputs.boxed());
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            let first = request(&mut ws).await;
            reply(&mut ws, installed(&first)).await;
            let mut clean = Value::Null;
            let views = [
                FrameView::Clean,
                FrameView::Decorated,
                FrameView::CleanPostPointing,
            ];
            for (i, view) in views.into_iter().enumerate() {
                let input = request(&mut ws).await;
                let jpeg = &input["observation"]["jpeg"];
                match view {
                    FrameView::Clean => clean = jpeg.clone(),
                    FrameView::Decorated => assert_ne!(*jpeg, clean),
                    FrameView::CleanPostPointing => assert_eq!(*jpeg, clean),
                }
                let delivery: FrameDelivery = read(input["delivery"].clone()).unwrap();
                assert_eq!(delivery.recipient, recipient);
                assert_eq!(delivery.view, view);
                assert_eq!(delivery.source.surface_id, 8);
                assert_eq!(delivery.source.observation_id.get(), 17);
                assert_eq!(delivery.frame.stream_generation, 7);
                assert_eq!(delivery.frame.sequence, i as u64 + 1);
                let mut foreign = delivery;
                foreign.recipient =
                    FrameRecipient::FrameTap(crate::host::ClientId(uuid::Uuid::nil()));
                for ack in [foreign, delivery] {
                    reply(&mut ws, json!({"type":"frame_delivery","delivery":ack})).await;
                }
            }
            assert_eq!(request(&mut ws).await["type"], "end");
            reply(&mut ws, json!({"type":"end"})).await;
        };
        let (result, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        let result = result.unwrap();
        assert_eq!(result[0], started(1));
        assert_eq!(result.len(), 4);
        for (event, view) in result[1..].iter().zip([
            FrameView::Clean,
            FrameView::Decorated,
            FrameView::CleanPostPointing,
        ]) {
            assert!(
                matches!(event, BrainEvent::FrameReceipt {epoch, delivery} if *epoch == ROTATION.epoch() && delivery.view == view && delivery.source.observation_id.get() == 17)
            );
        }
        assert_eq!(brain.usage().images_sent, 3);
    }

    #[test]
    fn retired_origin_cannot_acknowledge_a_frame_on_the_same_exchange() {
        let initial = projection(&SessionContext::default());
        let (owner, current) = ExchangeContext::open(initial, || None, ExchangeContext::current);
        let mut state = Lifecycle {
            owner: current,
            capabilities: CAPABLE,
            ..Default::default()
        };
        let ctx = context(ExecutionMode::Standard);
        let frame = state.frame(&ctx, Value::Null, 17, 6, None).unwrap();
        owner.send_modify(|s| s.response.origin.turn_id += 1);
        let mut ack = json!({"type":"frame_delivery", "delivery":frame["delivery"]});
        let event = state
            .acknowledge(&ctx, &mut ack, &UsageMeter::default())
            .unwrap();
        assert_eq!(event, None);
        assert!(state.clean.is_none());
    }

    #[tokio::test]
    async fn routed_gateway_declaration_does_not_count_as_an_install_ack() {
        let (listener, events, brain) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            assert_eq!(request(&mut ws).await["type"], "text");
            reply(&mut ws, json!({"type":"capabilities", "lifecycle":CAPABLE})).await;
            assert_eq!(request(&mut ws).await["type"], "install_snapshot");
            assert!(brain.supports_pointing());
            reply(&mut ws, json!({"type":"end"})).await;
        };
        let (result, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert!(matches!(result, Err(ModelError::Protocol(_))));
    }

    #[tokio::test]
    async fn legacy_gateway_reports_the_missing_operation_before_upload() {
        let profile: ProfileConfig =
            toml::from_str("adapter='aggregate'\nendpoint='http://127.0.0.1:1'").unwrap();
        let brain = build(&profile, Some("test")).unwrap().brain;
        assert!(!brain.supports_pointing());
        let replacement = Arc::new(
            projection(&SessionContext::default())
                .handover
                .snapshot
                .clone(),
        );
        let flush = BrainInput::FlushEpoch {
            rotation: ROTATION,
            replacement,
        };
        for (input, op) in [
            (flush, LifecycleOperation::InstallSnapshot),
            (BrainInput::RotateEpoch(ROTATION), LifecycleOperation::Drain),
            (pointing(screen(), None), LifecycleOperation::Pointing),
        ] {
            let mut events = brain.open(
                context(ExecutionMode::Standard),
                stream::iter([input]).boxed(),
            );
            assert!(
                matches!(events.try_next().await, Err(ModelError::Unsupported(missing)) if missing == op)
            );
        }
        let mut partial = Lifecycle::default();
        partial.capabilities.pointing = true;
        let result = partial.frame(&context(ExecutionMode::Standard), Value::Null, 17, 6, None);
        assert!(matches!(
            result,
            Err(ModelError::Unsupported(LifecycleOperation::FrameDelivery))
        ));
    }

    async fn grounded_stream(
        mode: ExecutionMode,
    ) -> (TcpListener, Output<BrainEvent>, Arc<dyn Brain>) {
        let (listener, ctx, brain) = grounded_gateway(mode).await;
        let input = stream::iter([BrainInput::Text("find save".into())])
            .chain(stream::pending())
            .boxed();
        (listener, brain.open(ctx, input), brain)
    }

    #[tokio::test]
    async fn websocket_budget_blocks_new_brain_input_but_allows_end() {
        for end in [false, true] {
            let (listener, mut ctx, brain) = grounded_gateway(ExecutionMode::Standard).await;
            ctx.budget = Some(crate::models::BudgetGuard::new(|| true));
            let input = (!end).then(|| BrainInput::Text("paid".into()));
            let events = brain.open(ctx, stream::iter(input).boxed());
            let server = async {
                let mut ws = accept_async(listener.accept().await.unwrap().0)
                    .await
                    .unwrap();
                if end {
                    let frame = ws.next().await.unwrap().unwrap();
                    let request: Value = serde_json::from_slice(&frame.into_data()).unwrap();
                    assert_eq!(request["input"]["type"], "end");
                    ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
                } else {
                    assert!(!matches!(ws.next().await, Some(Ok(frame)) if frame.is_text()));
                }
            };
            let (result, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
            if end {
                assert!(result.unwrap().is_empty());
            } else {
                assert!(
                    matches!(result, Err(ModelError::Unavailable(reason)) if reason == "Session spending limit reached")
                );
            }
        }
    }

    #[tokio::test]
    async fn grounded_gateway_declares_only_inspection_and_canvas_in_guide() {
        for mode in [ExecutionMode::Guide, ExecutionMode::Standard] {
            let (listener, events, _) = grounded_stream(mode).await;
            let server = async {
                let mut ws = accept_async(listener.accept().await.unwrap().0)
                    .await
                    .unwrap();
                let frame = ws.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_slice(&frame.into_data()).unwrap();
                ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
                request
            };
            let (result, request) = tokio::join!(events.try_collect::<Vec<_>>(), server);
            assert!(result.unwrap().is_empty());
            let tools = request["tools"]
                .as_array()
                .expect("gateway tool declarations");
            let names: HashSet<_> = tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            if mode == ExecutionMode::Guide {
                assert_eq!(
                    names,
                    HashSet::from([
                        "inspect", "circle", "box", "arrow", "label", "annotate", "clear"
                    ])
                );
            } else {
                assert!(names.contains("click") && names.contains("drag"));
            }
            let inspect = tools.iter().find(|tool| tool["name"] == "inspect").unwrap();
            let target = &inspect["parameters"]["properties"]["target"];
            assert_eq!(target["required"], json!(["query"]));
            assert!(target["properties"].get("point").is_none());
            assert_eq!(target["additionalProperties"], false);
        }
    }

    fn update(id: u64, body: Value) -> Value {
        json!({
            "type":"update",
            "envelope":{"session_id":"test", "generation_id":7, "seq":id,
                "command_id": format!("tool-{id}"), "scene_revision":0},
            "update":body
        })
    }

    #[tokio::test]
    async fn guide_rejects_mutating_batches_and_accepts_a_corrected_annotation() {
        let (listener, mut events, _) = grounded_stream(ExecutionMode::Guide).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let inspect = update(1, json!({"ready":{"inspect":{"target":{"query":"Save"}}}}));
            let click = update(
                2,
                json!({"ready":{"click":{"target":{"query":"Save"},"button":"left","count":1}}}),
            );
            let launch = update(
                3,
                json!({"semantic_action":{"intent":"launch_app","target":"Notes","expected_effect":"opened"}}),
            );
            let annotation = update(4, json!({"ready":"clear"}));
            for (batch, statuses) in [
                (json!([inspect, click]), &["skipped", "failed"][..]),
                (launch, &["failed"][..]),
            ] {
                ws.send(Message::text(batch.to_string())).await.unwrap();
                for &status in statuses {
                    let frame = ws.next().await.unwrap().unwrap();
                    let feedback: Value = serde_json::from_slice(&frame.into_data()).unwrap();
                    let result = &feedback["input"]["result"];
                    assert_eq!(result["status"], status);
                    if status == "failed" {
                        assert!(result["error"].as_str().unwrap().contains("Guide"));
                    }
                }
            }
            ws.send(Message::text(annotation.to_string()))
                .await
                .unwrap();
            ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
        };
        let client = async {
            let event = events.try_next().await.unwrap().unwrap();
            assert!(
                matches!(&event, BrainEvent::Update {envelope, ..} if envelope.command_id == "tool-4"),
                "{event:?}"
            );
            assert!(events.try_next().await.unwrap().is_none());
        };
        tokio::join!(client, server);
    }

    #[tokio::test]
    async fn warm_gateway_matches_tools_to_the_response_that_requested_them() {
        let (listener, _, brain) = grounded_gateway(ExecutionMode::Standard).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let inputs = stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed();
        let (owner, mut events) = open_projected(&*brain, &SessionContext::default(), inputs);
        owner.send_modify(|s| s.response.exchange.prompt_epoch = EpochId(0));
        let (advanced, ready) = tokio::sync::oneshot::channel();
        tx.send(BrainInput::Text("first".into())).unwrap();
        let client = async {
            assert_eq!(events.try_next().await.unwrap(), Some(started(1)));
            assert!(matches!(
                events.try_next().await.unwrap(),
                Some(BrainEvent::Update { envelope, .. }) if envelope.command_id == "tool-0"
            ));
            owner.send_modify(|s| s.response.exchange.stream_turn += 1);
            advanced.send(()).unwrap();
            assert_eq!(events.try_next().await.unwrap(), Some(BrainEvent::Finished));
            owner.send_modify(|s| {
                s.response.origin.turn_id += 1;
                s.response.origin.generation_id = 8;
            });
            tx.send(BrainInput::Text("second".into())).unwrap();
            assert!(matches!(
                events.try_next().await.unwrap(),
                Some(BrainEvent::Update { envelope, .. })
                    if envelope.command_id == "tool-3" && envelope.generation_id == 8
            ));
            assert_eq!(events.try_next().await.unwrap(), None);
        };
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            assert_eq!(request(&mut ws).await["text"], "first");
            reply(&mut ws, json!({"type":"capabilities", "lifecycle":CAPABLE})).await;
            let install = request(&mut ws).await;
            reply(&mut ws, installed(&install)).await;
            let proposal = |id| update(id, json!({"ready":"clear"}));
            reply(&mut ws, proposal(0)).await;
            ready.await.unwrap();
            reply(&mut ws, json!([proposal(1), {"type":"finished"}])).await;
            let msg = ws.next().await.unwrap().unwrap();
            let second: Value = serde_json::from_slice(&msg.into_data()).unwrap();
            assert_eq!(second["input"]["text"], "second");
            assert_eq!(second["generation_id"], 8);
            let mut fresh = proposal(3);
            fresh["envelope"]["generation_id"] = json!(8);
            reply(&mut ws, json!([proposal(2), fresh])).await;
            reply(&mut ws, json!({"type":"end"})).await;
        };
        tokio::join!(client, server);
    }

    #[tokio::test]
    async fn interruption_retires_an_atomic_batch_and_late_proposals_on_that_stream() {
        let (listener, events, _) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            request(&mut ws).await;
            let proposal = |id| update(id, json!({"ready":{"text":"obsolete"}}));
            let batch = json!([proposal(1), {"type":"interrupted"}, proposal(2)]);
            ws.feed(Message::text(batch.to_string())).await.unwrap();
            reply(&mut ws, proposal(3)).await;
            assert!(!matches!(ws.next().await, Some(Ok(_))));
        };
        let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert_eq!(events.unwrap(), [BrainEvent::Interrupted]);
    }

    #[tokio::test]
    async fn rejected_interrupted_websocket_batch_keeps_controls_without_feedback() {
        let (listener, events, brain) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let stop = update(1, json!({"ready":"stop"}));
            let bad = update(
                2,
                json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
            );
            let cancel = update(3, json!({"cancelled":"abort"}));
            let batch = json!([stop, bad, {"type":"interrupted"}, cancel, {"type":"finished"}]);
            ws.send(Message::text(batch.to_string())).await.unwrap();
            assert!(!matches!(ws.next().await, Some(Ok(frame)) if frame.is_text()));
        };
        let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert_eq!(brain.usage().retries, 0);
        let events = events.unwrap();
        assert!(
            matches!(events.as_slice(), [
                BrainEvent::Update { update: Update::Ready(Action::Stop), .. },
                BrainEvent::Interrupted,
                BrainEvent::Update { update: Update::Cancelled(reason), .. }
            ] if reason == "abort"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn interrupted_http_stream_ignores_trailing_calls_before_correction() {
        let profile = toml::from_str("adapter='aggregate'\nendpoint='http://127.0.0.1:1'").unwrap();
        let mut gateway = Gateway::build_with_lifecycle(
            &profile,
            Some("test"),
            Billing::default(),
            Default::default(),
        )
        .unwrap();
        Arc::get_mut(&mut gateway).unwrap().motor = MotorMode::Grounded;
        let ctx = context(ExecutionMode::Standard);
        let mut state = GatewayStream {
            lifecycle: Lifecycle {
                mode: ctx.execution_mode,
                ..Default::default()
            },
            barrier: None,
            pending: VecDeque::new(),
            recovery: Recovery::default(),
            pending_retry: None,
            suppress_next_finished: false,
        };
        assert_eq!(
            state
                .brain_reply(&ctx, &gateway, json!({"type":"interrupted"}))
                .unwrap(),
            [BrainEvent::Interrupted]
        );
        let bad = update(
            1,
            json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
        );
        let stop = update(2, json!({"ready":"stop"}));
        let batch = state
            .brain_reply(&ctx, &gateway, json!([bad, stop, {"type":"finished"}]))
            .unwrap();
        assert!(state.pending.is_empty() && state.pending_retry.is_none());
        assert!(matches!(
            batch.as_slice(),
            [
                BrainEvent::Update {
                    update: Update::Ready(Action::Stop),
                    ..
                },
                BrainEvent::Finished
            ]
        ));
    }

    #[tokio::test]
    async fn grounded_rejection_does_not_swallow_a_prior_turn_withdrawal() {
        let (listener, events, _) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let bad = update(
                1,
                json!({"ready":{"inspect":{"target":{"query":"Save","point":{"x":0.5,"y":0.5}}}}}),
            );
            let withdrawal = json!({"type":"tool_withdrawn","command_id":"prior","turn_id":3});
            ws.send(Message::text(json!([bad, withdrawal]).to_string()))
                .await
                .unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let feedback: Value = serde_json::from_slice(&frame.into_data()).unwrap();
            assert_eq!(feedback["input"]["result"]["code"], "TARGET_MODE_MISMATCH");
            ws.send(Message::text(r#"{"type":"finished"}"#))
                .await
                .unwrap();
            ws.send(Message::text(r#"{"type":"end"}"#)).await.unwrap();
        };
        let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert_eq!(
            events.unwrap(),
            [BrainEvent::ToolWithdrawn {
                command_id: "prior".into(),
                turn_id: 3
            }]
        );
    }

    #[tokio::test]
    async fn gateway_counts_usage_and_one_retry_per_rejected_batch() {
        let (listener, events, brain) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let skipped = update(1, json!({"ready":"clear"}));
            let mut bad = update(
                2,
                json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
            );
            bad["usage"] = json!({"input_tokens":18,"cached_input_tokens":4});
            ws.send(Message::text(json!([skipped, bad]).to_string()))
                .await
                .unwrap();
            for _ in 0..2 {
                ws.next().await.unwrap().unwrap();
            }
            for event in [
                json!({"type":"finished","usage":{"output_tokens":3}}),
                json!({"type":"text_delta","text":"Done","usage":{"input_tokens":12}}),
                json!({"type":"end","usage":{"output_tokens":2}}),
            ] {
                ws.send(Message::text(event.to_string())).await.unwrap();
            }
        };
        let (events, ()) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert_eq!(events.unwrap(), [BrainEvent::TextDelta("Done".into())]);
        let usage = brain.usage();
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.cached_input_tokens, 4);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.retries, 1);
    }

    #[tokio::test]
    async fn a_text_only_correction_renews_grounded_retries_for_the_next_turn() {
        let (listener, events, _) = grounded_stream(ExecutionMode::Standard).await;
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            ws.next().await.unwrap().unwrap();
            let bad = |id| {
                update(
                    id,
                    json!({"ready":{"move":{"target":{"point":{"x":0.5,"y":0.5}}}}}),
                )
            };
            for event in [
                bad(1),
                bad(2),
                json!({"type":"text_delta","text":"Save is hidden"}),
                json!({"type":"finished"}),
                bad(3),
                update(4, json!({"ready":{"move":{"target":{"query":"Save"}}}})),
                json!({"type":"end"}),
            ] {
                ws.send(Message::text(event.to_string())).await.unwrap();
            }
            ws
        };
        let (events, _socket) = tokio::join!(events.try_collect::<Vec<_>>(), server);
        assert!(matches!(events.unwrap().as_slice(), [
            BrainEvent::TextDelta(_),
            BrainEvent::Finished,
            BrainEvent::Update {envelope, ..}
        ] if envelope.command_id == "tool-4"));
    }

    #[test]
    fn gateway_requires_an_endpoint_and_an_external_credential() {
        let mut profile: ProfileConfig = toml::from_str("adapter='aggregate'").unwrap();
        assert!(matches!(
            build(&profile, Some("test")),
            Err(ModelError::Config(_))
        ));
        profile.endpoint = Some("https://gateway.example.test/v1".into());
        assert!(matches!(build(&profile, None), Err(ModelError::Config(_))));
        let error = build(&profile, Some("invalid\nprivate-value"))
            .err()
            .unwrap();
        assert!(!format!("{error:?}").contains("private-value"));
    }
}
