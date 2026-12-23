//! Responses reasoning, messages and tool calls retain provider output order.
use super::{
    ModelError, ProfileConfig,
    chat::Call,
    history::HttpEpoch,
    media, openai_compat,
    transport::{AttemptError, Transport, invalid_response, provider_message},
};
use crate::models::exchange::bounded::{Assistant, Client, Codec, Settings};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

pub(in crate::models) type Responses = Client<ResponsesCodec>;
#[derive(Clone)]
pub(in crate::models) struct ResponsesCodec {
    reasoning_effort: Option<String>,
    supports_store_false: bool,
}

struct PendingCall {
    call: Call,
    item_id: Option<String>,
    finalized: bool,
    completed: Option<Value>,
}

#[derive(Default)]
pub(in crate::models) struct Reply {
    text: String,
    text_index: Option<u64>,
    items: Vec<(u64, Value)>,
    saw_refusal_delta: bool,
    calls: BTreeMap<u64, PendingCall>,
    indices: HashMap<String, u64>,
}

fn check_id(field: Option<&Value>) -> Result<Option<&str>, ModelError> {
    match field {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.is_empty() => Ok(Some(id.as_str())),
        Some(_) => Err(invalid_response()),
    }
}

fn output_index(record: &Value) -> Result<Option<u64>, ModelError> {
    record
        .get("output_index")
        .map(|v| v.as_u64().ok_or_else(invalid_response))
        .transpose()
}

impl Reply {
    fn stage(mut self) -> Assistant {
        if !self.text.is_empty()
            && !self
                .items
                .iter()
                .any(|(_, item)| item["type"] == "message" && item["role"] == "assistant")
        {
            let index = self
                .text_index
                .or_else(|| self.calls.keys().next().copied());
            self.items.push((
                index.unwrap_or(u64::MAX),
                json!({"type":"message","role":"assistant","content":self.text}),
            ));
        }
        let mut calls = Vec::with_capacity(self.calls.len());
        for (index, pending) in self.calls {
            let call = pending.call;
            // Some streams end after arguments.done, without a completed item.
            let item = pending.completed.unwrap_or_else(|| {
                json!({"type":"function_call","call_id":call.id,
                    "name":call.name,"arguments":call.arguments})
            });
            self.items.push((index, item));
            calls.push(call);
        }
        self.items.sort_by_key(|(index, _)| *index);
        Assistant {
            text: self.text,
            items: self.items.into_iter().map(|(_, item)| item).collect(),
            calls,
        }
    }

    fn emit_text(&mut self, output_index: Option<&Value>, value: &Value) -> Result<(), ModelError> {
        let text = value.as_str().ok_or_else(invalid_response)?;
        if let Some(index) = output_index.and_then(Value::as_u64) {
            self.text_index.get_or_insert(index);
        }
        self.text.push_str(text);
        Ok(())
    }

    fn resolve_call(
        &self,
        index: Option<u64>,
        top_id: Option<&Value>,
        item: &Value,
    ) -> Result<(u64, Option<String>), ModelError> {
        let top = check_id(top_id)?;
        let nested = check_id(item.get("id"))?;
        if let (Some(a), Some(b)) = (top, nested)
            && a != b
        {
            return Err(invalid_response());
        }
        let item_id = top.or(nested);
        let known = item_id.and_then(|id| self.indices.get(id).copied());
        let index = match index {
            None => known.ok_or_else(invalid_response)?,
            Some(index) => {
                if known.is_some_and(|i| i != index) {
                    return Err(invalid_response());
                }
                index
            }
        };
        if let (Some(id), Some(existing)) = (item_id, self.calls.get(&index))
            && existing.item_id.as_deref().is_some_and(|bound| bound != id)
        {
            return Err(invalid_response());
        }
        Ok((index, item_id.map(str::to_owned)))
    }

    fn item(
        &mut self,
        index: Option<u64>,
        top_id: Option<&Value>,
        mut item: Value,
        is_done: bool,
    ) -> Result<(), ModelError> {
        if item["type"].as_str().ok_or_else(invalid_response)? != "function_call" {
            if is_done {
                self.items.push((index.unwrap_or(u64::MAX), item));
            }
            return Ok(());
        }
        let (index, item_id) = self.resolve_call(index, top_id, &item)?;
        if let Some(pending) = self.calls.get_mut(&index) {
            if !is_done
                || item["call_id"]
                    .as_str()
                    .is_some_and(|id| id != pending.call.id)
                || item["name"]
                    .as_str()
                    .is_some_and(|name| name != pending.call.name)
            {
                return Err(invalid_response());
            }
            finalize_arguments(pending, &item["arguments"])?;
            item["call_id"] = json!(pending.call.id);
            item["name"] = json!(pending.call.name);
            pending.completed = Some(item);
            if pending.item_id.is_none()
                && let Some(id) = item_id
            {
                self.indices.insert(id.clone(), index);
                pending.item_id = Some(id);
            }
        } else {
            if let Some(id) = &item_id {
                self.indices.insert(id.clone(), index);
            }
            let call_id = item["call_id"].as_str().ok_or_else(invalid_response)?;
            let name = item["name"].as_str().ok_or_else(invalid_response)?;
            let initial = if is_done {
                ""
            } else {
                match item.get("arguments") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    Some(_) => return Err(invalid_response()),
                }
            };
            let mut pending = PendingCall {
                call: Call {
                    id: call_id.into(),
                    name: name.into(),
                    arguments: initial.into(),
                    extra_content: None,
                },
                item_id,
                finalized: false,
                completed: None,
            };
            if is_done {
                finalize_arguments(&mut pending, &item["arguments"])?;
                pending.completed = Some(item);
            }
            self.calls.insert(index, pending);
        }
        Ok(())
    }

    fn arguments(&mut self, record: &Value) -> Result<(), ModelError> {
        let (index, item_id) = self.resolve_call(
            output_index(record)?,
            record.get("item_id"),
            &record["item"],
        )?;
        let pending = self.calls.get_mut(&index).ok_or_else(invalid_response)?;
        if pending.item_id.is_none()
            && let Some(id) = item_id
        {
            self.indices.insert(id.clone(), index);
            pending.item_id = Some(id);
        }
        if record["type"] == "response.function_call_arguments.delta" {
            if pending.finalized {
                return Err(invalid_response());
            }
            pending
                .call
                .arguments
                .push_str(record["delta"].as_str().ok_or_else(invalid_response)?);
        } else {
            finalize_arguments(pending, &record["arguments"])?;
        }
        Ok(())
    }
}

// Both done events may repeat the full arguments with different JSON formatting.
fn finalize_arguments(pending: &mut PendingCall, arguments: &Value) -> Result<(), ModelError> {
    let value = arguments.as_str().ok_or_else(invalid_response)?;
    if value.is_empty() {
        return Err(invalid_response());
    }
    if pending.call.arguments.is_empty() {
        pending.call.arguments.push_str(value);
    } else if pending.call.arguments != value
        && pending.call.args()?
            != serde_json::from_str::<Value>(value).map_err(|_| invalid_response())?
    {
        return Err(invalid_response());
    }
    pending.finalized = true;
    Ok(())
}

impl Responses {
    pub(in crate::models) fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        motor: super::MotorMode,
        vision: media::Vision,
    ) -> Result<Self, ModelError> {
        let (codec, transport) = Self::wire(profile, key)?;
        Self::create(codec, transport, profile, motor, vision)
    }

    pub(in crate::models) fn wire(
        profile: &ProfileConfig,
        key: Option<&str>,
    ) -> Result<(ResponsesCodec, Transport), ModelError> {
        if profile.model_id().is_none() {
            return Err(ModelError::Config(format!(
                "{} requires a model",
                profile.adapter
            )));
        }
        let endpoint = super::transport::parse_endpoint(profile.endpoint_url()?)?;
        let transport = Transport::new(endpoint.as_str(), key, "authorization")?;
        let codec = ResponsesCodec {
            reasoning_effort: profile.reasoning_effort.clone(),
            supports_store_false: profile
                .supports_store_false
                .unwrap_or_else(|| official_openai_responses(&endpoint)),
        };
        Ok((codec, transport))
    }
}

fn official_openai_responses(endpoint: &url::Url) -> bool {
    matches!(
        endpoint.as_str().trim_end_matches('/'),
        "https://api.openai.com/v1" | "https://api.openai.com/v1/responses"
    )
}

impl Codec for ResponsesCodec {
    type Reply = Reply;

    fn user(&self, text: &str) -> Value {
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
    }
    fn attach_image(
        &self,
        turn: &mut Vec<Value>,
        data: &str,
        detail: &str,
    ) -> Result<(), ModelError> {
        let image = json!({"type":"input_image","detail":detail,"image_url":format!("data:image/jpeg;base64,{data}")});
        // Mutable indexing would insert "content": null into a function_call_output.
        if let Some(Value::Array(parts)) = turn.last_mut().and_then(|m| m.get_mut("content")) {
            parts.push(image);
        } else {
            turn.push(json!({"type":"message","role":"user","content":[image]}));
        }
        Ok(())
    }
    fn answer(&self, call: &Call, result: &Value) -> Value {
        json!({"type":"function_call_output","call_id":call.id,"output":result.to_string()})
    }
    fn request(
        &self,
        cfg: &Settings,
        mut tools: Vec<Value>,
        epoch: &HttpEpoch,
        messages: Vec<Value>,
    ) -> Result<reqwest::RequestBuilder, ModelError> {
        for tool in &mut tools {
            tool["type"] = json!("function");
            // Preserve optional arguments such as click.button and inspect.target.
            tool["strict"] = json!(false);
        }
        let mut body = json!({
            "model":cfg.model, "instructions":super::base_instructions(cfg.motor, epoch.mode(), true), "stream":true,
            "store":false, "include":["reasoning.encrypted_content"],
            "tools":tools,
        });
        body["input"] = Value::Array(messages);
        if !epoch.prefix.is_empty() {
            body["input"].as_array_mut().unwrap().insert(
                0,
                json!({"type":"message","role":"user","content":epoch.prefix}),
            );
        }
        openai_compat::cache(&mut body, &cfg.cache);
        if let Some(effort) = &self.reasoning_effort {
            body["reasoning"] = json!({"effort":effort});
        }
        super::verify_client_replay(&body, self.supports_store_false)?;
        Ok(cfg.transport.post("/responses").json(&body))
    }

    fn absorb(&self, reply: &mut Reply, mut record: Value) -> Result<bool, AttemptError> {
        match record["type"].as_str() {
            Some("response.output_text.delta" | "response.refusal.delta") => {
                if record["delta"] == "" {
                    return Ok(false);
                }
                if record["type"] == "response.refusal.delta" {
                    reply.saw_refusal_delta = true;
                }
                reply.emit_text(record.get("output_index"), &record["delta"])?;
            }
            Some("response.refusal.done") => {
                if !reply.saw_refusal_delta {
                    reply.emit_text(record.get("output_index"), &record["refusal"])?;
                }
                reply.saw_refusal_delta = false;
            }
            Some("response.output_item.added" | "response.output_item.done") => {
                let item = record["item"].take();
                reply.item(
                    output_index(&record)?,
                    record.get("item_id"),
                    item,
                    record["type"] == "response.output_item.done",
                )?;
            }
            Some(
                "response.function_call_arguments.delta" | "response.function_call_arguments.done",
            ) => reply.arguments(&record)?,
            Some("response.completed") => {
                // The terminal array can contain items absent from the stream.
                // Reconcile calls against their deltas and replay the array once.
                if let Some(output) = record
                    .pointer_mut("/response/output")
                    .and_then(Value::as_array_mut)
                {
                    reply.items.clear();
                    let mut calls = 0;
                    for (index, item) in output.drain(..).enumerate() {
                        calls += usize::from(item["type"] == "function_call");
                        reply.item(Some(index as u64), None, item, true)?;
                    }
                    if calls != reply.calls.len() {
                        return Err(invalid_response().into());
                    }
                }
                return Ok(true);
            }
            Some("response.failed") => {
                let error = &record["response"]["error"];
                let err = AttemptError::provider(
                    ModelError::Protocol(provider_message("Response failed", error)),
                    error,
                );
                return Err(err);
            }
            Some("response.incomplete") => {
                return Err(ModelError::Protocol("Response incomplete".into()).into());
            }
            _ => {}
        }

        Ok(false)
    }
    fn text(reply: &Reply) -> &str {
        &reply.text
    }
    fn finish(&self, reply: Reply, completed: bool, _done: bool) -> Result<Assistant, ModelError> {
        if !completed {
            return Err(ModelError::Protocol(
                "Responses stream ended before response.completed".into(),
            ));
        }
        Ok(reply.stage())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_keeps_opaque_items_in_output_order_with_or_without_calls() {
        let codec = ResponsesCodec {
            reasoning_effort: None,
            supports_store_false: true,
        };
        let reasoning = json!({"type":"reasoning","id":"rs","encrypted_content":"opaque"});
        let timing = json!({"type":"timing","elapsed_ms":12});
        let call = json!({"type":"function_call","id":"fc","call_id":"c","name":"inspect",
                          "arguments":"{}","status":"completed"});
        let message =
            json!({"type":"message","role":"assistant","phase":"final_answer","content":[]});
        for items in [
            vec![reasoning.clone(), timing.clone(), message.clone()],
            vec![reasoning, call, timing, message],
        ] {
            let mut reply = Reply::default();
            for (index, item) in items.iter().enumerate().rev() {
                let record =
                    json!({"type":"response.output_item.done","output_index":index,"item":item});
                codec
                    .absorb(&mut reply, record)
                    .map_err(|e| e.error)
                    .unwrap();
            }
            let assistant = codec.finish(reply, true, false).unwrap();
            assert_eq!(assistant.items, items);
            assert!(assistant.text.is_empty());

            let mut reply = Reply::default();
            let completed = json!({"type":"response.completed","response":{"output":items}});
            assert!(
                codec
                    .absorb(&mut reply, completed)
                    .map_err(|e| e.error)
                    .unwrap()
            );
            assert_eq!(codec.finish(reply, true, false).unwrap().items, items);
        }
    }
}
