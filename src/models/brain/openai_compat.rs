//! Chat Completions framing shared by DeepSeek, Cerebras and compatible servers.
use serde_json::{Value, json};

use super::{ModelError, chat::Reply, transport::invalid_response};

fn call_index(
    reply: &Reply,
    part: &Value,
    id: Option<&str>,
    position: u64,
    count: usize,
) -> Result<u64, ModelError> {
    if !part["index"].is_null() {
        return part["index"].as_u64().ok_or_else(invalid_response);
    }
    if let Some(id) = id {
        let mut matched = reply
            .calls
            .iter()
            .filter(|(_, call)| call.id == id)
            .map(|(index, _)| *index);
        if let (Some(index), None) = (matched.next(), matched.next()) {
            return Ok(index);
        }
    }
    if count == 1
        && reply.calls.len() == 1
        && let Some((&index, call)) = reply.calls.first_key_value()
        && (call.id.is_empty() || id.is_none_or(|id| id == call.id))
    {
        return Ok(index);
    }
    // An unindexed fragment cannot identify one of several calls by position alone.
    if let Some(call) = reply.calls.get(&position)
        && count == reply.calls.len()
        && !call.id.is_empty()
        && id == Some(call.id.as_str())
    {
        return Ok(position);
    }
    if !reply.calls.contains_key(&position)
        && reply.calls.len() as u64 == position
        && (position == 0 || reply.calls.keys().next_back() == Some(&(position - 1)))
    {
        return Ok(position);
    }
    Err(invalid_response())
}

pub(super) fn absorb(reply: &mut Reply, record: &Value) -> Result<bool, ModelError> {
    let choices = record["choices"].as_array().ok_or_else(invalid_response)?;
    let Some(choice) = choices.first() else {
        return Ok(false);
    }; // usage-only chunk
    let delta = choice
        .get("delta")
        .filter(|v| !v.is_null())
        .unwrap_or(&choice["message"]);
    if let Some(text) = delta["content"].as_str() {
        reply.text.push_str(text);
    }
    if let Some(raw) = delta["reasoning_content"].as_str() {
        reply.reasoning.get_or_insert_default().push_str(raw);
    }
    if let Some(calls) = delta["tool_calls"].as_array() {
        for (position, part) in calls.iter().enumerate() {
            let id = match &part["id"] {
                Value::Null => None,
                Value::String(s) => (!s.is_empty()).then_some(s.as_str()),
                _ => return Err(invalid_response()),
            };
            let index = call_index(reply, part, id, position as u64, calls.len())?;
            let call = reply.calls.entry(index).or_default();
            if let Some(id) = id {
                if !call.id.is_empty() && call.id != id {
                    return Err(invalid_response());
                }
                call.id = id.to_owned();
            }
            if let Some(extra) = part.get("extra_content").filter(|v| !v.is_null()) {
                match &call.extra_content {
                    None => call.extra_content = Some(extra.clone()),
                    Some(previous) if previous != extra => return Err(invalid_response()),
                    Some(_) => {}
                }
            }
            let function = &part["function"];
            if let Some(name) = function["name"].as_str().filter(|s| !s.is_empty())
                && call.name != name
            {
                call.name.push_str(name);
            }
            match &function["arguments"] {
                Value::String(s) => call.arguments.push_str(s),
                args @ Value::Object(_) if call.arguments.is_empty() => {
                    call.arguments = args.to_string()
                }
                Value::Null => {}
                _ => return Err(invalid_response()),
            }
        }
    }
    match &choice["finish_reason"] {
        Value::String(reason)
            if reason == "stop" || (reason == "tool_calls" && !reply.calls.is_empty()) =>
        {
            Ok(true)
        }
        Value::Null => Ok(choice["message"].is_object()),
        _ => {
            // A terminal choice can still be followed by a usage-only chunk.
            reply.truncated = true;
            Ok(true)
        }
    }
}

pub(super) fn assistant(reply: &Reply) -> Value {
    let mut message = json!({"role":"assistant","content":reply.text});
    if !reply.calls.is_empty() {
        message["tool_calls"] = Value::Array(
            reply
                .calls
                .values()
                .map(|call| {
                    let mut part = json!({"id":call.id,"type":"function",
                        "function":{"name":call.name,"arguments":call.arguments}});
                    if let Some(extra) = &call.extra_content {
                        part["extra_content"] = extra.clone();
                    }
                    part
                })
                .collect(),
        );
    }
    message
}

pub(in crate::models) fn cache(body: &mut Value, config: &crate::config::ProviderCacheConfig) {
    if let Some(key) = &config.prompt_cache_key {
        body["prompt_cache_key"] = json!(key);
    }
    if let Some(slot) = config.id_slot {
        body["id_slot"] = json!(slot);
    }
    if let Some(enabled) = config.cache_prompt.or(config.id_slot.map(|_| true)) {
        body["cache_prompt"] = json!(enabled);
    }
}

#[tokio::test]
async fn explicit_cache_opt_out_survives_live_frame_replacement() {
    let body = crate::models::exchange::bounded::tests::two_frames(
        "openai-compat",
        &[json!({"choices":[{"finish_reason":"stop","delta":{"content":"ok"}}]})],
    )
    .await;
    assert_eq!(body["id_slot"], 3);
    assert_eq!(body["cache_prompt"], false);
    assert_eq!(body["messages"][0]["content"], "first");
    assert_eq!(body["messages"][2]["content"][1]["type"], "image_url");
}
