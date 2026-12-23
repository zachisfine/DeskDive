//! OpenAI Realtime and the event vocabulary shared with compatible WS peers.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use url::Url;

use crate::{
    config::EpochSnapshot,
    models::{
        ContinuationTrigger, ImagePrerequisite, InteractiveCapabilities, ModelError,
        NegotiatedSession, Pcm, ProfileConfig, UsageScope,
        brain::{
            MotorMode, media,
            transport::{self, Socket, Transport, invalid_response, receive_live, send},
        },
        exchange::interactive::{
            AudioPolicy, Completion, Event, Frames, InteractiveWire, Live, Outbound, ToolCall,
            instruction_parts, negotiate,
        },
    },
};

fn endpoint(profile: &ProfileConfig) -> Result<Url, ModelError> {
    let mut url = transport::parse_endpoint(profile.endpoint_url()?)?;
    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        _ => "ws",
    };
    url.set_scheme(scheme)
        .map_err(|_| ModelError::Config("Invalid realtime endpoint".into()))?;
    let path = url.path().trim_end_matches('/');
    let base = path
        .strip_suffix("/v1/realtime")
        .or_else(|| path.strip_suffix("/v1"))
        .unwrap_or(path);
    url.set_path(&format!("{base}/v1/realtime"));
    Ok(url)
}

pub(in crate::models) fn route(profile: &ProfileConfig) -> Result<Url, ModelError> {
    let mut url = endpoint(profile)?;
    if let Some(model) = profile.model.as_deref() {
        url.query_pairs_mut().append_pair("model", model);
    } else if url.host_str() == Some("api.openai.com") {
        return Err(ModelError::Config(
            "OpenAI Realtime requires a model".into(),
        ));
    }
    Ok(url)
}

/// Neither user input nor tools can run before the session update is acknowledged.
pub(in crate::models) async fn update_session(
    socket: &mut Socket,
    mut session: Value,
) -> Result<Value, ModelError> {
    let mut created = receive_live(socket).await?.ok_or_else(invalid_response)?;
    if created["type"] != "session.created" {
        return Err(ModelError::Protocol("Expected session.created".into()));
    }
    let initial = &mut created["session"];
    if initial["capabilities"]["tools"] == false || initial["tools"] == false {
        session.as_object_mut().unwrap().remove("tools");
    }
    send(socket, json!({"type":"session.update","session":session})).await?;
    let mut ack = receive_live(socket).await?.ok_or_else(invalid_response)?;
    if ack["type"] != "session.updated" {
        return Err(ModelError::Protocol("Expected session.updated".into()));
    }
    let mut updated = ack["session"].take();
    if !updated.is_object() || updated.get("capabilities").is_some_and(|v| !v.is_object()) {
        return Err(invalid_response());
    }
    if let Some(declarations) = initial["capabilities"].as_object() {
        for (name, value) in declarations {
            if updated["capabilities"][name].is_null() {
                updated["capabilities"][name] = value.clone();
            }
        }
    }
    if updated["id"].is_null() && initial["id"].is_string() {
        updated["id"] = initial["id"].take();
    }
    if initial["tools"] == false || initial["capabilities"]["tools"] == false {
        updated["tools"] = json!(false);
    }
    Ok(updated)
}

pub(in crate::models) async fn configure(
    socket: &mut Socket,
    session: Value,
) -> Result<(), ModelError> {
    setup_session(socket, session).await.map(|_| ())
}

async fn setup_session(
    socket: &mut Socket,
    mut session: Value,
) -> Result<NegotiatedSession, ModelError> {
    let format = json!({"type":"audio/pcm","rate":24000});
    session["type"] = json!("realtime");
    session["output_modalities"] = json!(["audio"]);
    session["audio"] = json!({
        "input":{"format":format,"turn_detection":{
            "type":"server_vad","create_response":false,"interrupt_response":false
        }},
        "output":{"format":format}
    });
    let tools = session.get("tools").is_some();
    let ack = update_session(socket, session).await?;
    let detection = &ack["audio"]["input"]["turn_detection"];
    if detection["create_response"] == true || detection["interrupt_response"] == true {
        return Err(ModelError::Protocol(
            "Expected manual realtime response control".into(),
        ));
    }
    negotiate(
        &ack,
        InteractiveCapabilities {
            audio_input: true,
            audio_output: true,
            vision: true,
            tools,
            image_prerequisite: Some(ImagePrerequisite::None),
            continuation: Some(ContinuationTrigger::ResponseCreate),
            cancellation: true,
            truncate: true,
            usage: UsageScope::PerRequest,
            ..Default::default()
        },
    )
}

#[derive(Clone, Default)]
pub(in crate::models) struct OpenAiRealtime {
    transcription: Option<String>,
    previous_sample: Option<i16>,
    pending_calls: Vec<Value>,
}

impl OpenAiRealtime {
    pub(in crate::models) fn client(
        profile: &ProfileConfig,
        key: Option<&str>,
        motor: MotorMode,
        speech: bool,
    ) -> Result<Live, ModelError> {
        let mut wire = Self::default();
        let url = if speech {
            let mut url = endpoint(profile)?;
            url.query_pairs_mut().append_pair("intent", "transcription");
            wire.transcription = Some(profile.model.clone().ok_or_else(|| {
                ModelError::Config("Realtime transcription requires a model".into())
            })?);
            url
        } else {
            route(profile)?
        };
        Ok(Live::with_wire(
            Transport::realtime(url, key)?,
            wire,
            motor,
            true,
            profile,
        ))
    }

    // 16 kHz capture to 24 kHz PCM. Retain the half-covered output sample
    // across packets, including callbacks with an odd number of samples.
    fn audio(&mut self, pcm: Pcm) -> Pcm {
        let mut out = Vec::with_capacity(pcm.len() * 3 / 2 + 1);
        for sample in pcm {
            if let Some(previous) = self.previous_sample.take() {
                out.push(((i32::from(previous) + i32::from(sample)) / 2) as i16);
            } else {
                self.previous_sample = Some(sample);
            }
            out.push(sample);
        }
        out
    }
}

impl InteractiveWire for OpenAiRealtime {
    fn setup<'a>(
        &'a self,
        socket: &'a mut Socket,
        prefix: &'a EpochSnapshot,
        tools: Option<Vec<Value>>,
        base: Option<&'a str>,
    ) -> crate::models::wire::Setup<'a> {
        Box::pin(async move {
            if let Some(model) = &self.transcription {
                let ack = update_session(
                    socket,
                    json!({
                        "type":"transcription",
                        "audio":{"input":{"format":{"type":"audio/pcm","rate":24000},
                            "transcription":{"model":model},"turn_detection":{"type":"server_vad"}}}
                    }),
                )
                .await?;
                if ack["type"] != "transcription" {
                    return Err(ModelError::Protocol(
                        "Expected a transcription session".into(),
                    ));
                }
                return negotiate(
                    &ack,
                    InteractiveCapabilities {
                        audio_input: true,
                        usage: UsageScope::PerRequest,
                        ..Default::default()
                    },
                );
            }
            let session = instructions(tools.unwrap_or_default(), prefix, false, base);
            setup_session(socket, session).await
        })
    }

    fn audio_policy(&self) -> AudioPolicy {
        AudioPolicy::Buffered
    }

    fn encode(&mut self, message: Outbound<'_>) -> Frames {
        match message {
            Outbound::Audio(pcm) => encode(Outbound::Audio(self.audio(pcm)), true),
            Outbound::Commit if self.transcription.is_some() => {
                json!({"type":"input_audio_buffer.commit"}).into()
            }
            other => encode(other, true),
        }
    }

    fn cancel(&self, id: &str) -> Option<Value> {
        Some(json!({"type":"response.cancel","response_id":id}))
    }

    fn decode(
        &mut self,
        mut value: Value,
        stale: &dyn Fn(Option<&str>) -> bool,
    ) -> Result<Vec<Event>, ModelError> {
        let id = value["response"]["id"]
            .as_str()
            .or_else(|| value["response_id"].as_str());
        match value["type"].as_str() {
            Some("conversation.item.input_audio_transcription.delta")
                if self.transcription.is_some() =>
            {
                return Ok(vec![Event::Transcript(
                    value["delta"].as_str().ok_or_else(invalid_response)?.into(),
                )]);
            }
            Some("response.created") if !stale(id) => self.pending_calls.clear(),
            Some("input_audio_buffer.speech_started") => self.pending_calls.clear(),
            // An argument event may also accompany a cancelled or incomplete
            // response. Only its successful terminal packet authorizes a batch.
            Some("response.function_call_arguments.done") if !stale(id) => {
                self.pending_calls.push(value);
                return Ok(Vec::new());
            }
            Some("response.done") if !stale(id) => {
                let mut pending = std::mem::take(&mut self.pending_calls);
                // Peers can omit response.created. A successful completion
                // still cannot adopt arguments tagged for another response.
                pending.retain(|call| {
                    call["response_id"]
                        .as_str()
                        .is_none_or(|tag| Some(tag) == id)
                });
                let response = &mut value["response"];
                if response["status"] == "completed" {
                    if let Some(output) = response["output"]
                        .as_array_mut()
                        .filter(|items| !items.is_empty())
                    {
                        // Some compatible peers only repeat the call ID at completion.
                        // Match by ID so an incomplete sibling cannot escape validation.
                        for item in output.iter_mut().filter(|item| {
                            item["type"] == "function_call" && item.get("arguments").is_none()
                        }) {
                            let call = pending
                                .iter()
                                .find(|p| p["call_id"] == item["call_id"])
                                .ok_or_else(invalid_response)?;
                            if item.get("name").is_some_and(|name| name != &call["name"]) {
                                return Err(invalid_response());
                            }
                            *item = call.clone();
                        }
                    } else if !pending.is_empty() {
                        response["output"] = Value::Array(pending);
                    }
                }
            }
            _ => {}
        }
        decode(value, stale)
    }
}

pub(in crate::models) fn instructions(
    mut tools: Vec<Value>,
    prefix: &EpochSnapshot,
    stable: bool,
    base: Option<&str>,
) -> Value {
    for tool in &mut tools {
        tool["type"] = json!("function");
    }
    let mut session = json!({"instructions":instruction_parts(prefix,stable,base).join("\n")});
    if !tools.is_empty() {
        session["tools"] = Value::Array(tools);
    }
    session
}

fn item(data: Value) -> Value {
    json!({"type":"conversation.item.create","item":data})
}

pub(in crate::models) fn encode(message: Outbound<'_>, wait_for_screen: bool) -> Frames {
    let wait_for_screen =
        wait_for_screen && matches!(message, Outbound::Text(_) | Outbound::Answers { .. });
    let mut frames = Frames::default();
    match message {
        Outbound::Audio(pcm) => {
            let data: Vec<_> = pcm.into_iter().flat_map(i16::to_le_bytes).collect();
            return json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(data)})
                .into();
        }
        Outbound::Image(data) => {
            return item(json!({"type":"message","role":"user",
                "content":[{"type":"input_image","image_url":format!("data:image/jpeg;base64,{data}")}]})).into();
        }
        Outbound::Text(text) => frames.now.push(item(
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]}),
        )),
        Outbound::Answers { items, complete } => {
            frames.now.extend(items.into_iter().map(|answer| {
                item(json!({"type":"function_call_output","call_id":answer.id,"output":answer.output.to_string()}))
            }));
            if !complete {
                return frames;
            }
        }
        Outbound::Commit => frames.now.push(json!({"type":"input_audio_buffer.commit"})),
        Outbound::Respond => {}
        Outbound::Truncate {
            item_id,
            content_index,
            audio_end_ms,
        } => {
            return json!({"type":"conversation.item.truncate","item_id":item_id,
                "content_index":content_index,"audio_end_ms":audio_end_ms})
            .into();
        }
        Outbound::Playback { turn_id, samples } => {
            return json!({"type":"playback.ack","turn_id":turn_id,"played_samples":samples})
                .into();
        }
    }
    let trigger = json!({"type":"response.create"});
    if wait_for_screen {
        frames.after_screen = Some(trigger);
    } else {
        frames.now.push(trigger);
    }
    frames
}

fn call(value: &Value) -> Result<ToolCall, ModelError> {
    Ok(ToolCall {
        id: value["call_id"]
            .as_str()
            .ok_or_else(invalid_response)?
            .into(),
        name: value["name"].as_str().ok_or_else(invalid_response)?.into(),
        args: serde_json::from_str(value["arguments"].as_str().ok_or_else(invalid_response)?)
            .map_err(|_| ModelError::Protocol("Expected valid JSON function arguments".into())),
    })
}

pub(in crate::models) fn decode(
    mut value: Value,
    stale: &dyn Fn(Option<&str>) -> bool,
) -> Result<Vec<Event>, ModelError> {
    let id = value["response"]["id"]
        .as_str()
        .or_else(|| value["response_id"].as_str());
    let delta = || value["delta"].as_str().ok_or_else(invalid_response);
    let event = match value["type"].as_str().ok_or_else(invalid_response)? {
        "response.created" => Event::Started(id.map(String::from)),
        "input_audio_buffer.speech_stopped" => Event::SpeechStopped,
        "input_audio_buffer.speech_started" => Event::SpeechStarted,
        "conversation.item.input_audio_transcription.completed" => {
            let text = value["transcript"]
                .as_str()
                .ok_or_else(invalid_response)?
                .into();
            return Ok(vec![
                Event::Usage(value["usage"].take()),
                Event::Transcribed(text),
            ]);
        }
        "conversation.item.input_audio_transcription.failed" => {
            return Err(ModelError::Protocol("Realtime transcription failed".into()));
        }
        "response.done" => {
            let response = &value["response"];
            let status = match response["status"].as_str() {
                Some("cancelled") => Completion::Cancelled,
                _ if stale(id) => Completion::Completed,
                Some("completed") => {
                    let mut calls = Vec::new();
                    let mut tools = false;
                    for output in response["output"].as_array().into_iter().flatten() {
                        if matches!(
                            output["type"].as_str(),
                            Some("function_call" | "response.function_call_arguments.done")
                        ) {
                            tools = true;
                            // Some peers echo only call_id after an arguments event.
                            if output.get("name").is_some() || output.get("arguments").is_some() {
                                calls.push(call(output)?);
                            }
                        }
                    }
                    if tools {
                        Completion::Tools(calls)
                    } else {
                        Completion::Completed
                    }
                }
                _ => Completion::Failed,
            };
            Event::Done {
                id: id.map(String::from),
                usage: value["response"]["usage"].take(),
                status,
            }
        }
        // Filter superseded payloads before decoding PCM or parsing arguments.
        _ if stale(id) => return Ok(Vec::new()),
        "response.function_call_arguments.done" => {
            let mut call = call(&value)?;
            call.args = Ok(call.args?);
            Event::Calls(vec![call])
        }
        "engine.turn" => Event::EngineTurn(
            value["turn_id"]
                .as_str()
                .ok_or_else(invalid_response)?
                .into(),
        ),
        "playback.accepted" => Event::PlaybackAccepted(
            value["turn_id"]
                .as_str()
                .ok_or_else(invalid_response)?
                .into(),
        ),
        "response.output_audio.delta" | "response.audio.delta" => Event::Audio {
            pcm: media::pcm(delta()?)?,
            item: value["item_id"]
                .as_str()
                .zip(value["content_index"].as_u64())
                .map(|(id, index)| (id.to_owned(), index)),
        },
        "response.output_text.delta"
        | "response.output_audio_transcript.delta"
        | "response.text.delta"
        | "response.audio_transcript.delta" => Event::Text(delta()?.into()),
        _ => return Ok(Vec::new()),
    };
    Ok(vec![event])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::ExecutionMode,
        models::{
            brain::{MotorMode, base_instructions},
            exchange::interactive::tests::snapshot_with_memory,
        },
    };

    #[test]
    fn session_instructions_follow_motor_mode_and_session_kind() {
        let prefix = snapshot_with_memory();
        for (motor, targeting) in [
            (MotorMode::Direct, "normalized coordinates"),
            (MotorMode::Grounded, "query only"),
        ] {
            for mode in [
                ExecutionMode::Standard,
                ExecutionMode::DryRun,
                ExecutionMode::Guide,
            ] {
                let base = base_instructions(motor, mode, true);
                let session =
                    instructions(vec![json!({"name":"click"})], &prefix, true, Some(&base));
                let text = session["instructions"].as_str().unwrap();
                assert!(
                    text.starts_with(&base) && text.contains(targeting),
                    "{motor:?} {mode:?}"
                );
                assert_eq!(session["tools"][0]["type"], "function");
            }
        }
        let conversation = base_instructions(MotorMode::Direct, ExecutionMode::Standard, false);
        let session = instructions(Vec::new(), &prefix, false, Some(&conversation));
        assert!(
            session["instructions"]
                .as_str()
                .unwrap()
                .starts_with(&conversation)
        );
        assert!(session.get("tools").is_none());
        let speech = instructions(Vec::new(), &prefix, false, None);
        assert_eq!(speech["instructions"], "");
        assert!(speech.get("tools").is_none());
    }

    #[test]
    fn playback_reports_have_only_dialect_fields_and_no_response_trigger() {
        for (report, expected) in [
            (
                Outbound::Truncate {
                    item_id: "a",
                    content_index: 1,
                    audio_end_ms: 22,
                },
                json!({"type":"conversation.item.truncate","item_id":"a","content_index":1,"audio_end_ms":22}),
            ),
            (
                Outbound::Playback {
                    turn_id: "t",
                    samples: 528,
                },
                json!({"type":"playback.ack","turn_id":"t","played_samples":528}),
            ),
        ] {
            let frames = encode(report, true);
            assert_eq!(frames.now, [expected]);
            assert_eq!(frames.after_screen, None);
        }
        let audio = decode(
            json!({"type":"response.output_audio.delta","item_id":"a",
            "content_index":1,"delta":"AQD//w=="}),
            &|_| false,
        )
        .unwrap();
        assert!(matches!(&audio[0], Event::Audio{item: Some((id,1)), ..} if id == "a"));
    }

    #[test]
    fn terminal_without_a_start_cannot_adopt_another_responses_calls() {
        let mut wire = OpenAiRealtime::default();
        wire.decode(
            json!({"type":"response.function_call_arguments.done","response_id":"old",
            "call_id":"c","name":"inspect","arguments":"{}"}),
            &|_| false,
        )
        .unwrap();
        let events = wire
            .decode(
                json!({"type":"response.done","response":{"id":"new","status":"completed"}}),
                &|_| false,
            )
            .unwrap();
        assert!(matches!(
            events[0],
            Event::Done {
                status: Completion::Completed,
                ..
            }
        ));
    }

    #[test]
    fn retired_start_does_not_erase_current_arguments() {
        let mut wire = OpenAiRealtime::default();
        let stale = |id: Option<&str>| id == Some("old");
        wire.decode(
            json!({"type":"response.function_call_arguments.done","response_id":"new",
            "call_id":"c","name":"inspect","arguments":"{}"}),
            &stale,
        )
        .unwrap();
        wire.decode(
            json!({"type":"response.created","response":{"id":"old"}}),
            &stale,
        )
        .unwrap();
        let result = wire
            .decode(
                json!({"type":"response.done","response":{"id":"new","status":"completed"}}),
                &stale,
            )
            .unwrap();
        assert!(
            matches!(&result[0], Event::Done{status:Completion::Tools(calls), ..} if calls.len()==1)
        );
    }
}
