//! Gemini generateContent uses ordered Parts. Replay the model's original
//! parts, including any thought signatures, when returning function results.
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ModelError, MotorMode, ProfileConfig,
    chat::Call,
    history::HttpEpoch,
    media::Vision,
    tools::strip_additional_properties,
    transport::{AttemptError, Transport, invalid_response},
};
use crate::models::exchange::bounded::{Assistant, Client, Codec, Settings};

pub(crate) const OPERATIONAL: bool = true;

pub(in crate::models) type GeminiHttp = Client<Gemini>;
#[derive(Clone)]
pub(in crate::models) struct Gemini;

pub(in crate::models) fn endpoint(base: &str, model: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with(":generateContent") {
        return base.to_owned();
    }
    let model = model.strip_prefix("models/").unwrap_or(model);
    let version = if base.ends_with("/v1beta") || base.ends_with("/v1") {
        ""
    } else {
        "/v1beta"
    };
    format!("{base}{version}/models/{model}:generateContent")
}

impl GeminiHttp {
    pub(in crate::models) fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        motor: MotorMode,
        vision: Vision,
    ) -> Result<Self, ModelError> {
        let (codec, transport) = Self::wire(profile, key)?;
        Self::create(codec, transport, profile, motor, vision)
    }

    pub(in crate::models) fn wire(
        profile: &ProfileConfig,
        key: Option<&str>,
    ) -> Result<(Gemini, Transport), ModelError> {
        let model = profile
            .model_id()
            .ok_or_else(|| ModelError::Config("Gemini HTTP requires a model".into()))?;
        let url = endpoint(profile.endpoint_url()?, &model);
        let transport = Transport::new(&url, key, "x-goog-api-key")?;
        Ok((Gemini, transport))
    }
}

#[derive(Default)]
pub(in crate::models) struct Reply {
    text: String,
    calls: Vec<Call>,
    parts: Vec<Value>,
}

impl Codec for Gemini {
    type Reply = Reply;

    fn user(&self, text: &str) -> Value {
        json!({"role":"user","parts":[{"text":text}]})
    }
    fn attach_image(&self, turn: &mut Vec<Value>, data: &str, _: &str) -> Result<(), ModelError> {
        let last = turn.last_mut().ok_or_else(invalid_response)?;
        last["parts"]
            .as_array_mut()
            .ok_or_else(invalid_response)?
            .push(json!({"inlineData":{"mimeType":"image/jpeg","data":data}}));
        Ok(())
    }

    fn answer(&self, call: &Call, result: &Value) -> Value {
        let mut response = json!({"name":call.name,"response":{"result":result}});
        if let Some(id) = &call.extra_content {
            response["id"] = id.clone();
        }
        json!({"functionResponse":response})
    }
    fn answers(&self, parts: Vec<Value>) -> Vec<Value> {
        vec![json!({"role":"user","parts":parts})]
    }

    fn request(
        &self,
        cfg: &Settings,
        mut tools: Vec<Value>,
        epoch: &HttpEpoch,
        messages: Vec<Value>,
    ) -> Result<reqwest::RequestBuilder, ModelError> {
        for tool in &mut tools {
            strip_additional_properties(tool);
        }
        let mut body = json!({"tools":[{"functionDeclarations":tools}]});
        body["contents"] = Value::Array(messages);
        if !epoch.prefix.is_empty() {
            body["systemInstruction"] = json!({"parts":[{"text":epoch.prefix}]});
        }
        Ok(cfg.transport.post("").json(&body))
    }

    fn absorb(&self, reply: &mut Reply, mut record: Value) -> Result<bool, AttemptError> {
        let candidate = record
            .pointer_mut("/candidates/0")
            .ok_or_else(invalid_response)?;
        if let Some(reason) = candidate["finishReason"].as_str()
            && reason != "STOP"
        {
            return Err(ModelError::Protocol("Incomplete Gemini response".into()).into());
        }
        let parts = candidate["content"]["parts"]
            .as_array_mut()
            .ok_or_else(invalid_response)?;
        for part in parts.drain(..) {
            if let Some(function) = part.get("functionCall") {
                let id = function.get("id").and_then(Value::as_str);
                reply.calls.push(Call {
                    id: id
                        .map(str::to_owned)
                        .unwrap_or_else(|| Uuid::new_v4().to_string()),
                    name: function["name"]
                        .as_str()
                        .ok_or_else(invalid_response)?
                        .into(),
                    arguments: function
                        .get("args")
                        .map_or_else(|| "{}".into(), Value::to_string),
                    extra_content: id.map(|s| json!(s)),
                });
            } else if part["thought"] != true
                && let Some(text) = part["text"].as_str()
            {
                reply.text.push_str(text);
            }
            reply.parts.push(part);
        }
        Ok(true)
    }

    fn text(reply: &Reply) -> &str {
        &reply.text
    }
    fn finish(&self, reply: Reply, completed: bool, _: bool) -> Result<Assistant, ModelError> {
        if !completed || (reply.text.is_empty() && reply.calls.is_empty()) {
            return Err(invalid_response());
        }
        Ok(Assistant {
            text: reply.text,
            calls: reply.calls,
            items: vec![json!({"role":"model","parts":reply.parts})],
        })
    }
}

#[tokio::test]
async fn replay_keeps_signed_parts_in_order_and_one_inline_image() {
    let parts = json!([{"thought":true,"thoughtSignature":"opaque"},{"text":"ok"}]);
    let body = crate::models::exchange::bounded::tests::two_frames(
        "gemini-http",
        &[json!({"candidates":[{"finishReason":"STOP","content":{"parts":parts}}]})],
    )
    .await;
    let contents = &body["contents"];
    assert_eq!(contents[0]["parts"], json!([{"text":"first"}]));
    assert_eq!(contents[1]["parts"], parts);
    assert!(contents[2]["parts"][1]["inlineData"]["data"].is_string());
}
