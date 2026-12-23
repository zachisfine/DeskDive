//! Standalone diagnostics. Only protocol structure crosses the stderr boundary.
use std::{
    borrow::Cow,
    fmt,
    hash::{BuildHasher, RandomState},
    io::{self, Write},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::{StreamExt, TryStreamExt, future::BoxFuture, stream};
use serde_json::Value;

use super::{Brain, BrainEvent, BrainInput, Ctx, Input, Output, Usage, chat::Call, tools};
use crate::control::Update;

/// Opt in only after the CLI has selected a local, human-facing `run --dev`.
pub fn with_standalone_trace(brain: Arc<dyn Brain>) -> Arc<dyn Brain> {
    // Admission recognizes the disabled adapter by identity.
    if super::is_disabled(&brain) {
        return brain;
    }
    Arc::new(TracedBrain(brain))
}

struct TracedBrain(Arc<dyn Brain>);

impl Brain for TracedBrain {
    fn check_memory_reload(&self) -> Result<(), crate::models::ModelError> {
        self.0.check_memory_reload()
    }
    fn supports_pointing(&self) -> bool {
        self.0.supports_pointing()
    }

    fn turn_timeout(&self) -> Option<Duration> {
        self.0.turn_timeout()
    }

    fn retire_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, ()> {
        self.0.retire_session(session_id)
    }

    fn usage(&self) -> Usage {
        self.0.usage()
    }

    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);
        let trace = Trace {
            stream: NEXT_STREAM.fetch_add(1, Ordering::Relaxed),
            generation: ctx.generation_id,
        };
        let input = input.inspect(move |item| {
            if let BrainInput::ToolResult { command_id: id, .. } = item {
                trace.write(format_args!(
                    "event=tool_result command_id={}",
                    command_id(id)
                ));
            }
        });
        let mut events = self
            .0
            .open(ctx, input.boxed())
            .inspect_ok(move |event| trace.event(event));
        // The stream drives its own producer. Scope each poll so an unrelated
        // stream on the same executor cannot inherit the opt-in.
        stream::poll_fn(move |cx| ACTIVE.sync_scope(trace, || events.poll_next_unpin(cx))).boxed()
    }
}

#[derive(Clone, Copy)]
struct Trace {
    stream: u64,
    generation: u64,
}

tokio::task_local! {
    static ACTIVE: Trace;
}

impl Trace {
    fn event(&self, event: &BrainEvent) {
        match event {
            BrainEvent::Update { envelope, update } => {
                // Never buffer or render fragments. Even an unfinished command
                // has a safe identity and sequence at every flush boundary.
                let kind = match update {
                    Update::Begin(_) => "begin",
                    Update::Delta(_) => "delta",
                    Update::Cancelled(_) => "cancelled",
                    Update::Ready(_) => "ready",
                    Update::Block(_) => "block",
                    Update::SceneDelta { .. } => "scene_delta",
                    Update::SemanticAction { .. } => "semantic_action",
                    Update::StillExport => "still_export",
                };
                self.write(format_args!(
                    "event={kind} command_id={} seq={}",
                    command_id(&envelope.command_id),
                    envelope.seq
                ));
            }
            BrainEvent::ToolWithdrawn { command_id: id, .. } => {
                self.write(format_args!(
                    "event=withdrawn command_id={}",
                    command_id(id)
                ));
            }
            BrainEvent::TextDelta(_) => self.write(format_args!("event=text_delta")),
            BrainEvent::Finished => self.write(format_args!("event=finished")),
            BrainEvent::Interrupted => self.write(format_args!("event=interrupted")),
            _ => {}
        }
    }

    fn write(&self, fields: fmt::Arguments<'_>) {
        let _ = writeln!(
            io::stderr().lock(),
            "[dev] stream={} generation={} {fields}",
            self.stream,
            self.generation
        );
    }
}

// Provider IDs are untrusted too. Keep numbered command labels readable,
// and correlate opaque IDs with a per-process tag without retaining them.
fn command_id(id: &str) -> Cow<'_, str> {
    static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    if let Some((prefix, number)) = id.split_once(['-', '_'])
        && matches!(prefix, "cmd" | "call")
        && (1..=10).contains(&number.len())
        && number.bytes().all(|b| b.is_ascii_digit())
    {
        return Cow::Borrowed(id);
    }
    Cow::Owned(format!("#{:016x}", KEY.hash_one(id)))
}

pub(in crate::models) fn http_request() {
    let _ = ACTIVE.try_with(|trace| trace.write(format_args!("event=http_request")));
}

pub(super) fn http_status(status: u16) {
    let _ =
        ACTIVE.try_with(|trace| trace.write(format_args!("event=http_response status={status}")));
}

pub(super) fn tool(call: &Call, args: &Value, chat: bool) {
    let _ = ACTIVE.try_with(|trace| {
        // Walk the declaration, never arbitrary keys or values from the model.
        let fields: Vec<_> = tools::schema(&call.name)
            .and_then(|tool| tool["parameters"]["properties"].as_object())
            .into_iter()
            .flat_map(|properties| properties.keys().map(String::as_str))
            .chain(chat.then_some("finish_on_success"))
            .filter(|key| args.get(*key).is_some())
            .collect();
        let count = args.as_object().map_or(0, |object| object.len());
        trace.write(format_args!(
            "event=tool command_id={} fields={fields:?} extra_fields={}",
            command_id(&call.id),
            count - fields.len()
        ));
    });
}

// Record the parser boundary even if no Value can be recovered. Never
// format the input or the error message, both of which can contain secrets.
pub(super) fn json(
    field: &'static str,
    call: Option<&Call>,
    bytes: usize,
    parse: impl FnOnce() -> serde_json::Result<Value>,
) -> serde_json::Result<Value> {
    let Ok(trace) = ACTIVE.try_with(|trace| *trace) else {
        return parse();
    };
    let context = call
        .map(|call| {
            let name = tools::schema(&call.name)
                .and_then(|tool| tool["name"].as_str())
                .unwrap_or("<unknown>");
            format!(" command_id={} tool={name}", command_id(&call.id))
        })
        .unwrap_or_default();
    trace.write(format_args!(
        "event=parse parser=json field={field}{context} bytes={bytes}"
    ));
    parse().inspect_err(|error| {
        trace.write(format_args!(
            "event=malformed_json field={field}{context} category={:?} line={} column={}",
            error.classify(),
            error.line(),
            error.column()
        ));
    })
}
