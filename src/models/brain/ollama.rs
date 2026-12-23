//! Ollama's native /api/chat stream uses NDJSON and object-valued arguments.
//! Older servers omit tool IDs. Give control a local ID and reply by tool name.
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ModelError, ProfileConfig,
    chat::{Call, Reply},
    transport::invalid_response,
};

/// Map the profile's thinking flags to Ollama's native `think` field.
/// `thinking = false` wins; otherwise `reasoning_effort` selects a level.
pub(in crate::models) fn think(profile: &ProfileConfig) -> Result<Option<Value>, ModelError> {
    if profile.thinking == Some(false) {
        return Ok(Some(json!(false)));
    }
    if let Some(level) = profile
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|level| !level.is_empty())
    {
        let normalized = level.to_ascii_lowercase();
        return match normalized.as_str() {
            "none" => Ok(Some(json!(false))),
            "low" | "medium" | "high" => Ok(Some(json!(normalized))),
            _ => Err(ModelError::Config(
                "Ollama reasoning_effort must be one of low, medium, high, none".into(),
            )),
        };
    }
    Ok((profile.thinking == Some(true)).then_some(json!(true)))
}

pub(super) fn absorb(reply: &mut Reply, record: &Value) -> Result<bool, ModelError> {
    let message = &record["message"];
    if let Some(text) = message["content"].as_str() {
        reply.text.push_str(text);
    }
    if let Some(thinking) = message["thinking"].as_str() {
        reply.reasoning.get_or_insert_default().push_str(thinking);
    }
    if let Some(calls) = message["tool_calls"].as_array() {
        for call in calls {
            let function = &call["function"];
            let id = call["id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let name = function["name"]
                .as_str()
                .ok_or_else(invalid_response)?
                .to_owned();
            let arguments = function["arguments"].to_string();
            let index = reply.calls.len() as u64;
            reply.calls.insert(
                index,
                Call {
                    id,
                    name,
                    arguments,
                    extra_content: None,
                },
            );
        }
    }
    if record["done_reason"] == "length" {
        return Err(ModelError::Protocol("Incomplete Ollama response".into()));
    }
    record["done"].as_bool().ok_or_else(invalid_response)
}

pub(super) fn assistant(reply: &Reply) -> Result<Value, ModelError> {
    let mut message = json!({"role":"assistant","content":reply.text});
    if let Some(thinking) = &reply.reasoning {
        message["thinking"] = json!(thinking);
    }
    if !reply.calls.is_empty() {
        let mut calls = Vec::new();
        for call in reply.calls.values() {
            calls.push(json!({"function":{"name":call.name,"arguments":call.args()?}}));
        }
        message["tool_calls"] = Value::Array(calls);
    }
    Ok(message)
}

pub(in crate::models) fn usage(record: &Value) -> Value {
    json!({"input_tokens":record["prompt_eval_count"],"output_tokens":record["eval_count"]})
}

#[tokio::test]
async fn replay_keeps_thinking_and_attaches_images_only_to_the_tail() {
    let body = crate::models::exchange::bounded::tests::two_frames(
        "ollama",
        &[json!({"message":{"content":"ok","thinking":"reason"},"done":true})],
    )
    .await;
    assert_eq!(body["keep_alive"], "5m");
    let messages = &body["messages"];
    assert!(messages[0].get("images").is_none());
    assert_eq!(messages[1]["thinking"], "reason");
    assert_eq!(messages[2]["images"].as_array().unwrap().len(), 1);
}
