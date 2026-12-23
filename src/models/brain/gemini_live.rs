//! Gemini Live setup, media and function response framing.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use url::Url;

use super::{
    ModelError, MotorMode, ProfileConfig, media, tools,
    transport::{Socket, Transport, invalid_response, receive_live as receive, send},
};
pub(in crate::models) use crate::models::exchange::interactive::Live;
use crate::{
    config::EpochSnapshot,
    models::{
        ContinuationTrigger, ImagePrerequisite, InteractiveCapabilities, Pcm, UsageScope,
        exchange::{
            interactive::{
                AudioPolicy, Completion, Event, Frames, InteractiveWire, Outbound, ToolCall,
                instruction_parts, negotiate,
            },
            usage::gemini_usage,
        },
    },
};

const API_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

pub(in crate::models) fn endpoint(base: &str) -> Result<Url, ModelError> {
    let mut url = super::transport::parse_endpoint(base)?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(ModelError::Config(
            "Gemini Live endpoint must use ws:// or wss://".into(),
        ));
    }
    let path = url.path().trim_end_matches('/');
    let prefix = path.strip_suffix(API_PATH).unwrap_or(path);
    url.set_path(&format!("{prefix}{API_PATH}"));
    Ok(url)
}

pub(in crate::models) fn route(profile: &ProfileConfig) -> Result<(Url, &str), ModelError> {
    let model = profile.model.as_deref().unwrap_or("gemini-4-live");
    Ok((
        endpoint(profile.endpoint_url()?)?,
        model.strip_prefix("models/").unwrap_or(model),
    ))
}

#[derive(Clone)]
struct GeminiLive {
    model: String,
    stable_prefix: bool,
    media_resolution: Option<&'static str>,
}

/// Map the provider's `vision_detail` onto Gemini's `mediaResolution`; other values keep the API default.
fn media_resolution(detail: &str) -> Option<&'static str> {
    match detail {
        "low" => Some("MEDIA_RESOLUTION_LOW"),
        "high" => Some("MEDIA_RESOLUTION_HIGH"),
        _ => None,
    }
}

impl GeminiLive {
    fn request(
        &self,
        prefix: &EpochSnapshot,
        tools: Option<Vec<Value>>,
        base: Option<&str>,
    ) -> Value {
        let mut setup = json!({
            "model":self.model, "generationConfig":self.generation_config(),
            "inputAudioTranscription":{}, "outputAudioTranscription":{}
        });
        let parts: Vec<_> = instruction_parts(prefix, self.stable_prefix, base)
            .into_iter()
            .map(|text| json!({"text":text}))
            .collect();
        if !parts.is_empty() {
            setup["systemInstruction"] = json!({"parts":parts});
        }
        if let Some(tools) = tools.filter(|list| !list.is_empty()) {
            setup["tools"] = json!([{"functionDeclarations":gemini_declarations(tools)}]);
        }
        setup
    }

    fn generation_config(&self) -> Value {
        let mut config = json!({"responseModalities":["AUDIO"]});
        if let Some(resolution) = self.media_resolution {
            config["mediaResolution"] = json!(resolution);
        }
        config
    }
}

impl Live {
    pub(in crate::models) fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
    ) -> Result<Self, ModelError> {
        Self::with_motor(
            profile,
            key,
            MotorMode::Unspecified,
            media::Vision::default(),
        )
    }

    pub(in crate::models) fn with_motor(
        profile: &ProfileConfig,
        key: Option<&str>,
        motor: MotorMode,
        vision: media::Vision,
    ) -> Result<Self, ModelError> {
        let (url, model) = route(profile)?;
        let transport = Transport::new(url.as_str(), key, "x-goog-api-key")?;
        let wire = GeminiLive {
            model: format!("models/{model}"),
            stable_prefix: profile
                .cache
                .as_ref()
                .is_some_and(|c| c.gemini_prefix == Some(true)),
            media_resolution: media_resolution(&vision.image_detail),
        };
        Ok(Self::with_wire(transport, wire, motor, false, profile))
    }
}

fn gemini_declarations(mut tools: Vec<Value>) -> Vec<Value> {
    for decl in &mut tools {
        tools::strip_additional_properties(decl);
    }
    tools
}

impl InteractiveWire for GeminiLive {
    fn setup<'a>(
        &'a self,
        socket: &'a mut Socket,
        prefix: &'a EpochSnapshot,
        tools: Option<Vec<Value>>,
        base: Option<&'a str>,
    ) -> crate::models::wire::Setup<'a> {
        Box::pin(async move {
            let brain = tools.is_some();
            let setup = self.request(prefix, tools, base);
            send(socket, json!({"setup":setup})).await?;
            let ack = receive(socket).await?.ok_or_else(invalid_response)?;
            if !ack["setupComplete"].is_object() {
                return Err(ModelError::Protocol("Expected Gemini setupComplete".into()));
            }
            negotiate(
                &ack["setupComplete"],
                InteractiveCapabilities {
                    audio_input: true,
                    audio_output: true,
                    vision: brain,
                    tools: setup.get("tools").is_some(),
                    image_prerequisite: brain.then_some(ImagePrerequisite::None),
                    continuation: brain.then_some(ContinuationTrigger::ToolResponse),
                    usage: UsageScope::Live,
                    ..Default::default()
                },
            )
        })
    }

    fn audio_policy(&self) -> AudioPolicy {
        AudioPolicy::Continuous
    }

    fn encode(&mut self, message: Outbound<'_>) -> Frames {
        match message {
            Outbound::Text(text) => json!({"realtimeInput":{"text":text}}),
            Outbound::Audio(pcm) => {
                let bytes: Vec<_> = pcm.into_iter().flat_map(i16::to_le_bytes).collect();
                json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":STANDARD.encode(bytes)}}})
            }
            Outbound::Image(data) => {
                json!({"realtimeInput":{"video":{"mimeType":"image/jpeg","data":data}}})
            }
            Outbound::Commit => json!({"realtimeInput":{"audioStreamEnd":true}}),
            Outbound::Answers { items, .. } => {
                let responses: Vec<_> = items
                    .into_iter()
                    .map(|answer| {
                        let response = if answer.correction {
                            answer.output
                        } else {
                            json!({"result":answer.output})
                        };
                        json!({"id":answer.id,"name":answer.name,"response":response})
                    })
                    .collect();
                json!({"toolResponse":{"functionResponses":responses}})
            }
            Outbound::Respond => unreachable!("Gemini generates its own response"),
            Outbound::Playback { .. } | Outbound::Truncate { .. } => return Frames::default(),
        }.into()
    }

    fn decode(
        &mut self,
        value: Value,
        stale: &dyn Fn(Option<&str>) -> bool,
    ) -> Result<Vec<Event>, ModelError> {
        let mut events = Vec::new();
        if value.get("goAway").is_some() {
            events.push(Event::Rotate);
        }
        if let Some(usage) = value.get("usageMetadata") {
            events.push(Event::Usage(gemini_usage(usage)));
        }
        let content = &value["serverContent"];
        let eligible = content["interrupted"] != true && !stale(None);
        if eligible && let Some(call) = value.get("toolCall") {
            let calls = call["functionCalls"]
                .as_array()
                .filter(|calls| !calls.is_empty())
                .ok_or_else(|| {
                    ModelError::Protocol("Expected a nonempty functionCalls array".into())
                })?;
            events.push(Event::Calls(
                calls
                    .iter()
                    .map(|call| ToolCall {
                        id: call["id"].as_str().unwrap_or_default().into(),
                        name: call["name"].as_str().unwrap_or_default().into(),
                        args: Ok(if call["name"] == "save_screenshot" {
                            call["args"].clone()
                        } else {
                            call.get("args")
                                .filter(|v| !v.is_null())
                                .cloned()
                                .unwrap_or_else(|| json!({}))
                        }),
                    })
                    .collect(),
            ));
        }
        if content["interrupted"] == true {
            events.push(Event::Interrupted);
        }
        if let Some(text) = content["inputTranscription"]["text"].as_str() {
            events.push(Event::Transcript(text.into()));
        }
        if eligible {
            for part in content["modelTurn"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if let Some(data) = part.get("inlineData") {
                    events.push(Event::Audio {
                        pcm: decode_audio(data)?,
                        item: None,
                    });
                }
                if let Some(text) = part["text"].as_str() {
                    events.push(Event::Text(text.into()));
                }
            }
            if let Some(text) = content["outputTranscription"]["text"].as_str() {
                events.push(Event::Text(text.into()));
            }
        }
        if let Some(ids) = value["toolCallCancellation"]["ids"].as_array() {
            events.push(Event::Withdraw(
                ids.iter()
                    .map(|id| id.as_str().map(String::from).ok_or_else(invalid_response))
                    .collect::<Result<_, _>>()?,
            ));
        }
        if content["turnComplete"] == true {
            events.push(Event::Done {
                id: None,
                usage: Value::Null,
                status: Completion::Completed,
            });
        }
        Ok(events)
    }
}

fn is_pcm_24k(mime: &str) -> bool {
    let mut parts = mime.split(';');
    let Some(kind) = parts.next() else {
        return false;
    };
    if !kind.trim().eq_ignore_ascii_case("audio/pcm") {
        return false;
    }
    for param in parts {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        let Some((key, value)) = param.split_once('=') else {
            return false;
        };
        if !key.trim().eq_ignore_ascii_case("rate") || value.trim() != "24000" {
            return false;
        }
    }
    true
}

fn decode_audio(data: &Value) -> Result<Pcm, ModelError> {
    let mime = data["mimeType"].as_str().ok_or_else(invalid_response)?;
    if !is_pcm_24k(mime) {
        return Err(ModelError::Protocol("Expected 24 kHz PCM audio".into()));
    }
    media::pcm(data["data"].as_str().ok_or_else(invalid_response)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::ExecutionMode,
        models::brain::{base_instructions, history},
    };

    fn pcm(mime: &str, bytes: &[u8]) -> Value {
        json!({ "mimeType": mime, "data": STANDARD.encode(bytes) })
    }

    #[test]
    fn tool_free_brain_keeps_instructions_but_speech_never_receives_them() {
        let wire = GeminiLive {
            model: "models/live".into(),
            stable_prefix: false,
            media_resolution: None,
        };
        let prefix = EpochSnapshot {
            execution_mode: ExecutionMode::Guide,
            anchors: Default::default(),
            summary: "previous turn".into(),
            memory: None,
        };
        let base = base_instructions(MotorMode::Direct, prefix.execution_mode, false);
        let brain = wire.request(&prefix, Some(Vec::new()), Some(&base));
        let speech = wire.request(&prefix, None, None);
        assert!(
            brain["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("previous turn")
        );
        assert!(speech.get("systemInstruction").is_none());
        assert!(brain.get("tools").is_none() && speech.get("tools").is_none());
    }

    #[test]
    fn audio_is_little_endian_16_bit_samples_in_order() {
        let bytes = [0x01, 0x00, 0xff, 0xff, 0x00, 0x80, 0xff, 0x7f];
        for mime in ["audio/pcm;rate=24000", "audio/pcm"] {
            let samples = decode_audio(&pcm(mime, &bytes)).unwrap();
            assert_eq!(samples, [1, -1, i16::MIN, i16::MAX]);
        }
        assert!(decode_audio(&pcm("audio/pcm", &[])).unwrap().is_empty());
    }

    #[test]
    fn a_half_sample_is_rejected_instead_of_silently_dropped() {
        for len in [1, 3, 101] {
            assert!(
                decode_audio(&pcm("audio/pcm", &vec![0; len])).is_err(),
                "{len}"
            );
        }
    }

    #[test]
    fn other_formats_and_malformed_events_are_protocol_errors() {
        let bad = [
            pcm("audio/pcm;rate=16000", &[0, 0]),
            json!({ "data": "AAA=" }),
            json!({ "mimeType": "audio/pcm" }),
            json!({ "mimeType": "audio/pcm", "data": "not base64!" }),
        ];
        for data in bad {
            assert!(
                matches!(decode_audio(&data), Err(ModelError::Protocol(_))),
                "{data}"
            );
        }
    }

    #[test]
    fn gemini_declarations_omit_additional_properties_across_modes() {
        fn has_additional_properties(value: &Value) -> bool {
            match value {
                Value::Object(map) => {
                    map.contains_key("additionalProperties")
                        || map.values().any(has_additional_properties)
                }
                Value::Array(items) => items.iter().any(has_additional_properties),
                _ => false,
            }
        }

        for motor in [
            super::super::MotorMode::Direct,
            super::super::MotorMode::Grounded,
            super::super::MotorMode::Unspecified,
        ] {
            for mode in [
                ExecutionMode::Standard,
                ExecutionMode::StepConfirm,
                ExecutionMode::DryRun,
                ExecutionMode::Guide,
            ] {
                let decls =
                    gemini_declarations(history::declarations_for_mode(motor, mode, true, true));
                assert!(!decls.is_empty());
                for decl in &decls {
                    assert!(
                        !has_additional_properties(decl),
                        "unexpected additionalProperties in Gemini declaration {motor:?}/{mode:?}: {decl}"
                    );
                }
            }
        }
    }

    #[test]
    fn decode_audio_accepts_spaced_and_case_insensitive_24k_pcm_mime() {
        let bytes = [0x01, 0x00, 0xff, 0xff];
        for mime in [
            "audio/pcm; rate=24000",
            "Audio/PCM; RATE=24000",
            "audio/pcm; rate = 24000",
        ] {
            let samples = decode_audio(&pcm(mime, &bytes)).unwrap();
            assert_eq!(samples, [1, -1], "{mime}");
        }
        for bad in [
            "audio/pcm; rate=16000",
            "audio/pcm; rate=24000; channels=2",
            "audio/wav; rate=24000",
        ] {
            assert!(
                matches!(
                    decode_audio(&pcm(bad, &bytes)),
                    Err(ModelError::Protocol(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn decode_treats_null_tool_call_args_as_empty_object() {
        let mut wire = GeminiLive {
            model: "models/gemini-4-live".into(),
            stable_prefix: false,
            media_resolution: None,
        };
        let events = wire
            .decode(
                json!({
                    "toolCall": {
                        "functionCalls": [
                            {"id": "c1", "name": "clear", "args": null}
                        ]
                    }
                }),
                &|_| false,
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::Calls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "c1");
                assert_eq!(calls[0].name, "clear");
                assert_eq!(calls[0].args.as_ref().unwrap(), &json!({}));
            }
            _ => panic!("expected tool call event"),
        }
    }

    #[test]
    fn setup_sends_instructions_by_session_kind_and_mode() {
        let wire = GeminiLive {
            model: "models/gemini-4-live".into(),
            stable_prefix: true,
            media_resolution: None,
        };
        let prefix = crate::models::exchange::interactive::tests::snapshot_with_memory();
        let instructions = |setup: &Value| {
            setup["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .map(str::to_owned)
        };
        for motor in [MotorMode::Direct, MotorMode::Grounded] {
            for mode in [
                ExecutionMode::Standard,
                ExecutionMode::StepConfirm,
                ExecutionMode::DryRun,
                ExecutionMode::Guide,
            ] {
                let base = base_instructions(motor, mode, true);
                let setup = wire.request(&prefix, Some(vec![json!({"name":"click"})]), Some(&base));
                let text = instructions(&setup).unwrap();
                assert!(text.starts_with(&base), "{motor:?} {mode:?}");
                assert!(text.contains("Reference data only"), "{motor:?} {mode:?}");
                assert!(setup["tools"].is_array());
            }
        }
        // A conversational Brain without tools still gets instructions.
        let base = base_instructions(MotorMode::Direct, ExecutionMode::Standard, false);
        let setup = wire.request(&prefix, Some(Vec::new()), Some(&base));
        assert!(instructions(&setup).unwrap().starts_with(&base));
        assert!(setup.get("tools").is_none());
        // A transcription-only session gets no instructions and no memory.
        let setup = wire.request(&prefix, None, None);
        assert!(setup.get("systemInstruction").is_none());
        assert!(setup.get("tools").is_none());
        assert!(!setup.to_string().contains("remember this"));
    }

    #[test]
    fn vision_detail_sets_media_resolution_only_when_low_or_high() {
        let wire = |detail: &str| GeminiLive {
            model: "models/gemini-4-live".into(),
            stable_prefix: false,
            media_resolution: media_resolution(detail),
        };
        assert_eq!(
            wire("high").generation_config(),
            json!({"responseModalities":["AUDIO"],"mediaResolution":"MEDIA_RESOLUTION_HIGH"})
        );
        assert_eq!(
            wire("low").generation_config()["mediaResolution"],
            "MEDIA_RESOLUTION_LOW"
        );
        for detail in ["auto", "original"] {
            assert_eq!(
                wire(detail).generation_config(),
                json!({"responseModalities":["AUDIO"]}),
                "{detail}"
            );
        }
    }
}
