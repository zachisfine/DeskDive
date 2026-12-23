//! Messages API. Tool inputs arrive as JSON fragments indexed by content block.
use reqwest::RequestBuilder;
use serde_json::{Value, json};

use super::{
    ModelError, ProfileConfig,
    chat::Reply,
    transport::{Transport, invalid_response},
};

pub(in crate::models) enum Block {
    Text(String),
    Thinking { thinking: String, signature: String },
    Redacted(String),
    ToolUse,
}

/// Map `thinking = true` and `reasoning_effort` onto Anthropic's manual
/// extended-thinking budget. `None` keeps the request unchanged.
pub(in crate::models) fn thinking_budget(
    profile: &ProfileConfig,
) -> Result<Option<u32>, ModelError> {
    if profile.thinking != Some(true) {
        return Ok(None);
    }
    let effort = profile
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
        .unwrap_or("low");
    let budget = match effort.to_ascii_lowercase().as_str() {
        "minimal" | "low" => 1024,
        "medium" => 2048,
        "high" => 4096,
        "xhigh" | "max" => 8192,
        _ => {
            return Err(ModelError::Config(
                "Anthropic reasoning_effort must be one of minimal, low, medium, high, xhigh, max"
                    .into(),
            ));
        }
    };
    Ok(Some(budget))
}

pub(super) fn request(
    transport: &Transport,
    mut body: Value,
    declarations: Vec<Value>,
    thinking_budget: Option<u32>,
    breakpoint: bool,
) -> RequestBuilder {
    body["max_tokens"] = json!(thinking_budget.map_or(4096, |budget| budget + 4096));
    if let Some(budget) = thinking_budget {
        body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
    }
    body["tools"] = Value::Array(declarations.into_iter().map(|tool| json!({
        "name":tool["name"], "description":tool["description"], "input_schema":tool["parameters"],
    })).collect());
    if breakpoint && let Some(tool) = body["tools"].as_array_mut().unwrap().last_mut() {
        tool["cache_control"] = json!({"type":"ephemeral"});
    }
    let request = transport
        .post("/messages")
        .header("anthropic-version", "2023-06-01");
    let request = if thinking_budget.is_some() {
        request.header("anthropic-beta", "interleaved-thinking-2025-05-14")
    } else {
        request
    };
    request.json(&body)
}

fn start(
    reply: &mut Reply,
    index: u64,
    explicit_index: bool,
    block: &Value,
) -> Result<(), ModelError> {
    match block["type"].as_str() {
        Some("text") => {
            if reply.blocks.contains_key(&index) {
                return Err(invalid_response());
            }
            let text = match block.get("text") {
                None | Some(Value::Null) => "",
                Some(Value::String(text)) => text,
                Some(_) => return Err(invalid_response()),
            };
            reply.text.push_str(text);
            reply.blocks.insert(index, Block::Text(text.into()));
        }
        Some("thinking") => {
            if reply.blocks.contains_key(&index) {
                return Err(invalid_response());
            }
            let thinking = block["thinking"].as_str().unwrap_or_default();
            let signature = block["signature"].as_str().unwrap_or_default();
            reply.blocks.insert(
                index,
                Block::Thinking {
                    thinking: thinking.into(),
                    signature: signature.into(),
                },
            );
        }
        Some("redacted_thinking") => {
            if reply.blocks.contains_key(&index) {
                return Err(invalid_response());
            }
            let data = block["data"]
                .as_str()
                .filter(|data| !data.is_empty())
                .ok_or_else(invalid_response)?;
            reply.blocks.insert(index, Block::Redacted(data.into()));
        }
        Some("tool_use") => {
            if reply.calls.contains_key(&index)
                || (!explicit_index && !reply.calls.is_empty())
                || reply.blocks.contains_key(&index)
            {
                return Err(invalid_response());
            }
            let call = reply.calls.entry(index).or_default();
            call.id = block["id"].as_str().ok_or_else(invalid_response)?.into();
            call.name = block["name"].as_str().ok_or_else(invalid_response)?.into();
            if block["input"]
                .as_object()
                .is_some_and(|map| !map.is_empty())
            {
                call.arguments = block["input"].to_string();
            }
            reply.blocks.insert(index, Block::ToolUse);
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn absorb(reply: &mut Reply, record: &Value) -> Result<bool, ModelError> {
    if reply.protocol_error.is_some() {
        return Ok(record["type"].as_str() == Some("message_stop"));
    }
    let (index, explicit_index) = match record.get("index") {
        Some(v) if !v.is_null() => (v.as_u64().ok_or_else(invalid_response)?, true),
        _ => (0, false),
    };
    let delta = &record["delta"];
    match record["type"].as_str() {
        Some("content_block_start") => {
            start(reply, index, explicit_index, &record["content_block"])?
        }
        Some("content_block_delta") => match delta["type"].as_str() {
            Some("text_delta") => {
                let text = delta["text"].as_str().ok_or_else(invalid_response)?;
                match reply
                    .blocks
                    .entry(index)
                    .or_insert_with(|| Block::Text(String::new()))
                {
                    Block::Text(content) => content.push_str(text),
                    _ => return Err(invalid_response()),
                }
                reply.text.push_str(text);
            }
            Some("thinking_delta") => {
                let text = delta["thinking"].as_str().ok_or_else(invalid_response)?;
                match reply
                    .blocks
                    .entry(index)
                    .or_insert_with(|| Block::Thinking {
                        thinking: String::new(),
                        signature: String::new(),
                    }) {
                    Block::Thinking { thinking, .. } => thinking.push_str(text),
                    _ => return Err(invalid_response()),
                }
            }
            Some("signature_delta") => {
                let signature = delta["signature"].as_str().ok_or_else(invalid_response)?;
                match reply
                    .blocks
                    .entry(index)
                    .or_insert_with(|| Block::Thinking {
                        thinking: String::new(),
                        signature: String::new(),
                    }) {
                    Block::Thinking {
                        signature: value, ..
                    } => value.push_str(signature),
                    _ => return Err(invalid_response()),
                }
            }
            Some("input_json_delta") => {
                let call = reply.calls.get_mut(&index).ok_or_else(invalid_response)?;
                call.arguments.push_str(
                    delta["partial_json"]
                        .as_str()
                        .ok_or_else(invalid_response)?,
                );
            }
            _ => {}
        },
        Some("content_block_stop") => {
            if matches!(reply.blocks.get(&index), Some(Block::Thinking { signature, .. }) if signature.is_empty())
            {
                reply.protocol_error = Some("Incomplete Anthropic thinking block".into());
            }
            if let Some(call) = reply.calls.get_mut(&index)
                && call.arguments.is_empty()
            {
                call.arguments = "{}".into();
            }
        }
        Some("message_delta") if delta["stop_reason"] == "max_tokens" => {
            return Err(ModelError::Protocol("Incomplete Messages response".into()));
        }
        Some("message_stop") => return Ok(true),
        _ => {}
    }
    Ok(false)
}

// Object-valued protocols cannot echo malformed JSON. Only the replay
// has an empty object. Batch validation sees the original and sends feedback.
pub(super) fn assistant(reply: &Reply) -> Result<Value, ModelError> {
    let mut content = Vec::new();
    for (&index, block) in &reply.blocks {
        match block {
            Block::Text(text) => {
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
            }
            Block::Thinking {
                thinking,
                signature,
            } => {
                if signature.is_empty() {
                    return Err(ModelError::Protocol(
                        "Incomplete Anthropic thinking block".into(),
                    ));
                }
                content.push(json!({
                    "type": "thinking",
                    "thinking": thinking,
                    "signature": signature,
                }));
            }
            Block::Redacted(data) => {
                content.push(json!({"type": "redacted_thinking", "data": data}))
            }
            Block::ToolUse => {
                let call = reply.calls.get(&index).ok_or_else(invalid_response)?;
                content.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": call.args().unwrap_or_else(|_| json!({})),
                }));
            }
        }
    }
    Ok(json!({"role": "assistant", "content": content}))
}

pub(in crate::models) fn read_usage(total: &mut Value, record: &Value) {
    if let Some(start) = record.pointer("/message/usage").filter(|v| v.is_object()) {
        *total = start.clone();
    }
    if let Some(delta) = record["usage"].as_object() {
        for (key, value) in delta {
            total[key] = value.clone();
        }
    }
}

// The raw counts are disjoint. Fold them once when charging the attempt,
// including when the stream ends before message_stop.
pub(in crate::models) fn usage(total: &mut Value) {
    let cached = total["cache_read_input_tokens"]
        .as_u64()
        .unwrap_or_default();
    let created = total["cache_creation_input_tokens"]
        .as_u64()
        .unwrap_or_default();
    total["cached_input_tokens"] = json!(cached);
    total["input_tokens"] = json!(
        total["input_tokens"]
            .as_u64()
            .unwrap_or_default()
            .saturating_add(cached)
            .saturating_add(created)
    );
}

#[tokio::test]
async fn replay_preserves_signed_thinking_and_the_tool_breakpoint() {
    let thinking = json!({"type":"thinking","thinking":"reason","signature":"sig"});
    let body = crate::models::exchange::bounded::tests::two_frames(
        "anthropic",
        &[
            json!({"type":"content_block_start","index":0,"content_block":thinking}),
            json!({"type":"message_stop"}),
        ],
    )
    .await;
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.last().unwrap()["cache_control"]["type"], "ephemeral");
    assert_eq!(body["messages"][0]["content"], "first");
    assert_eq!(body["messages"][1]["content"][0], thinking);
    assert_eq!(body["messages"][2]["content"][1]["type"], "image");
}
