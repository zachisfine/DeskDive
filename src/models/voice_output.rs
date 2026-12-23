//! Optional PCM synthesis of committed final assistant replies.
use std::{sync::Arc, time::Duration};

use futures::future::BoxFuture;
use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, HeaderMap};
use serde_json::json;

use super::{
    ModelError, Pcm, PlaybackKey, SessionMeter,
    brain::transport::{Transport, parse_endpoint},
    catalog::is_local_host,
};
use crate::{audio::AudioBackend, config::VoiceOutputSettings};

pub trait VoiceOutput: Send + Sync {
    /// Mono signed PCM at play_keyed_24k's source rate. Reject incompatible
    /// formats before playback and leave the committed text intact.
    fn synthesize<'a>(&'a self, final_reply: &'a str) -> BoxFuture<'a, Result<Pcm, ModelError>>;
}

pub const PCM_RATE_HZ: u32 = crate::audio::TAP_PLAYBACK_RATE_HZ;
// Match the Owner's one-minute playback queue, including chunked responses.
const MAX_PCM_BYTES: usize = PCM_RATE_HZ as usize * 60 * size_of::<i16>();

/// The caller supplies only a committed final answer, never a streaming delta.
pub fn eligible(enabled: bool, brain_audio_output: bool, final_reply: &str) -> bool {
    enabled && !brain_audio_output && !final_reply.trim().is_empty()
}

/// Call after committing the text. Dropping this future cancels pending synthesis.
pub async fn play_final(
    output: Option<&dyn VoiceOutput>,
    brain_audio_output: bool,
    final_reply: &str,
    audio: &dyn AudioBackend,
    key: PlaybackKey,
) -> Result<(), ModelError> {
    if eligible(output.is_some(), brain_audio_output, final_reply)
        && let Some(output) = output
    {
        let pcm = output.synthesize(final_reply).await?;
        audio
            .play_keyed_24k(key, pcm)
            .await
            .map_err(|_| ModelError::Unavailable("Voice playback failed".into()))?;
    }
    Ok(())
}

struct Http {
    transport: Transport,
    model: Option<String>,
    voice: Option<String>,
    sample_rate: Option<u32>,
    meter: SessionMeter,
    local: bool,
}

/// Bind only the configured endpoint. No provider defaults or redirect fallback.
pub fn build(
    settings: &VoiceOutputSettings,
    api_key: Option<&str>,
    meter: SessionMeter,
) -> Result<Option<Arc<dyn VoiceOutput>>, ModelError> {
    if !settings.enabled {
        return Ok(None);
    }
    let endpoint = settings
        .endpoint
        .as_deref()
        .ok_or_else(|| ModelError::Config("Voice output requires an endpoint".into()))?;
    let mut url = parse_endpoint(endpoint)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ModelError::Config("Voice output requires HTTP".into()));
    }
    if settings.sample_rate.is_some_and(|rate| rate != PCM_RATE_HZ) {
        return Err(ModelError::Config(
            "Voice output requires 24 kHz PCM".into(),
        ));
    }
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/v1") && !path.ends_with("/audio/speech") {
        url.set_path(&format!("{path}/v1"));
    }
    Ok(Some(Arc::new(Http {
        transport: Transport::new(url.as_str(), api_key, "authorization")?,
        model: settings.model.clone(),
        voice: settings.voice.clone(),
        sample_rate: settings.sample_rate,
        meter,
        local: is_local_host(&url),
    })))
}

impl VoiceOutput for Http {
    fn synthesize<'a>(&'a self, final_reply: &'a str) -> BoxFuture<'a, Result<Pcm, ModelError>> {
        Box::pin(async move {
            let mut body = json!({"input": final_reply, "response_format": "pcm"});
            if let Some(model) = &self.model {
                body["model"] = json!(model);
            }
            if let Some(voice) = &self.voice {
                body["voice"] = json!(voice);
            }
            // Raw PCM carries no token counts or tariff. Apply the session's
            // unpriced-route rule without inventing a sixth CapabilityRole.
            if self.meter.exceeded() || (!self.local && self.meter.limit().is_some()) {
                return Err(ModelError::Unavailable(
                    "Voice output blocked by spending limit".into(),
                ));
            }
            self.meter.mark_unpriced();
            let mut response = self
                .transport
                .post("/audio/speech")
                .timeout(Duration::from_secs(60))
                .json(&body)
                .send()
                .await
                .map_err(transport_error)?;
            if !response.status().is_success() {
                return Err(ModelError::Transport(format!(
                    "HTTP {}",
                    response.status().as_u16()
                )));
            }
            if !compatible_pcm(response.headers(), self.sample_rate)
                || response
                    .content_length()
                    .is_some_and(|len| len > MAX_PCM_BYTES as u64)
            {
                return Err(invalid_pcm());
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
                if chunk.len() > MAX_PCM_BYTES - bytes.len() {
                    return Err(invalid_pcm());
                }
                bytes.extend_from_slice(&chunk);
            }
            let (samples, tail) = bytes.as_chunks::<2>();
            if samples.is_empty()
                || !tail.is_empty()
                || matches!(bytes.get(..4), Some(b"RIFF" | b"OggS" | b"fLaC"))
                || bytes.starts_with(b"ID3")
            {
                return Err(invalid_pcm());
            }
            Ok(samples.iter().map(|&s| i16::from_le_bytes(s)).collect())
        })
    }
}

fn transport_error(error: reqwest::Error) -> ModelError {
    if error.is_timeout() {
        ModelError::DeadlineExceeded
    } else {
        ModelError::Transport("Voice synthesis request failed".into())
    }
}

fn invalid_pcm() -> ModelError {
    ModelError::Protocol("Expected mono signed 16-bit little-endian PCM at 24 kHz".into())
}

// Raw s16le has no header. Require an explicit rate from configuration or
// the response, and reject any contradicting format declarations.
fn compatible_pcm(headers: &HeaderMap, configured_rate: Option<u32>) -> bool {
    let mut types = headers.get_all(CONTENT_TYPE).iter();
    let Some(mime) = types.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    if types.next().is_some() || headers.contains_key(CONTENT_ENCODING) {
        return false;
    }
    let mut parts = mime.split(';');
    let kind = parts.next().unwrap_or_default().trim();
    if !kind.eq_ignore_ascii_case("audio/pcm")
        && !kind.eq_ignore_ascii_case("application/octet-stream")
    {
        return false;
    }
    let mut rate = configured_rate;
    for param in parts {
        let Some((key, value)) = param.split_once('=') else {
            return false;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "rate" if value.parse() == Ok(PCM_RATE_HZ) => rate = Some(PCM_RATE_HZ),
            "channels" if value == "1" => {}
            "format" if value.eq_ignore_ascii_case("s16le") => {}
            _ => return false,
        }
    }
    rate == Some(PCM_RATE_HZ)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::MockAudio,
        models::{OutputId, brain::history::EpochId},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::timeout,
    };

    const KEY: PlaybackKey = PlaybackKey {
        epoch: EpochId(3),
        output_id: OutputId(4),
    };
    const REPLY: &str = "Committed reply 你好";

    async fn endpoint() -> (TcpListener, VoiceOutputSettings) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = VoiceOutputSettings {
            enabled: true,
            endpoint: Some(format!(
                "http://{}/v1/audio/speech",
                listener.local_addr().unwrap()
            )),
            model: Some("tts".into()),
            voice: Some("local".into()),
            sample_rate: Some(PCM_RATE_HZ),
        };
        (listener, settings)
    }

    async fn respond(listener: &TcpListener, status: u16, mime: &str, data: &[u8]) {
        let (socket, _) = timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut stream = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
        }
        assert!(headers.starts_with("POST /v1/audio/speech "));
        let len = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        let mut body = vec![0; len];
        stream.read_exact(&mut body).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"model":"tts","voice":"local","input":REPLY,"response_format":"pcm"})
        );
        let response = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        stream
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        stream.get_mut().write_all(data).await.unwrap();
    }

    #[tokio::test]
    async fn pcm_uses_the_committed_reply_and_original_playback_key() {
        let (listener, mut settings) = endpoint().await;
        let meter = SessionMeter::new(None);
        for (path, rate, mime) in [
            (
                "/v1/audio/speech",
                Some(PCM_RATE_HZ),
                "application/octet-stream",
            ),
            (
                "/v1/",
                None,
                "Audio/PCM; RATE=24000; channels=1; format=s16le",
            ),
            ("", Some(PCM_RATE_HZ), "audio/pcm"),
        ] {
            settings.endpoint = Some(format!("http://{}{path}", listener.local_addr().unwrap()));
            settings.sample_rate = rate;
            let output = build(&settings, None, meter.clone()).unwrap();
            let audio = MockAudio::new();
            let (result, ()) = tokio::join!(
                play_final(output.as_deref(), false, REPLY, &audio, KEY),
                respond(&listener, 200, mime, &[0x34, 0x12, 0, 0x80, 0xff, 0xff]),
            );
            result.unwrap();
            assert_eq!(audio.playback_key(), Some(KEY));
            assert_eq!(audio.take_playback(), [vec![0x1234, i16::MIN, -1]]);
        }
        assert!(meter.has_unknown());
    }

    #[tokio::test]
    async fn reject_incompatible_or_missing_format_before_playback() {
        let (listener, mut settings) = endpoint().await;
        let audio = MockAudio::new();
        let meter = SessionMeter::new(None);
        settings.sample_rate = Some(16_000);
        assert!(matches!(
            build(&settings, None, meter.clone()),
            Err(ModelError::Config(_))
        ));
        settings.sample_rate = Some(PCM_RATE_HZ);
        let output = build(&settings, None, meter).unwrap();
        for (mime, data) in [
            ("audio/wav", &[0, 0][..]),
            ("audio/pcm;rate=16000", &[0, 0]),
            ("audio/pcm;rate=24000;channels=2", &[0; 4]),
            ("audio/pcm;rate=24000;format=f32le", &[0; 4]),
            ("audio/pcm;rate=24000", b"RIFF....WAVE"),
            ("audio/pcm;rate=24000", &[0]),
            ("audio/pcm;rate=24000", &[]),
        ] {
            let (result, ()) = tokio::join!(
                play_final(output.as_deref(), false, REPLY, &audio, KEY),
                respond(&listener, 200, mime, data),
            );
            assert!(matches!(result, Err(ModelError::Protocol(_))), "{mime}");
            assert_eq!(audio.playback_key(), None);
        }
    }

    #[test]
    fn raw_audio_requires_an_explicit_rate_and_cannot_override_it() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "audio/pcm".parse().unwrap());
        assert!(!compatible_pcm(&headers, None));
        headers.append(CONTENT_TYPE, "audio/pcm;rate=16000".parse().unwrap());
        assert!(!compatible_pcm(&headers, Some(PCM_RATE_HZ)));
    }

    #[tokio::test]
    async fn disabled_blank_and_brain_audio_skip_http_and_playback() {
        let (listener, settings) = endpoint().await;
        let audio = MockAudio::new();
        let meter = SessionMeter::new(None);
        let disabled = build(&Default::default(), None, meter.clone()).unwrap();
        assert!(disabled.is_none());
        let output = build(&settings, None, meter.clone()).unwrap();
        for (voice, brain_audio, text) in [
            (&disabled, false, REPLY),
            (&output, true, REPLY),
            (&output, false, " \n "),
        ] {
            play_final(voice.as_deref(), brain_audio, text, &audio, KEY)
                .await
                .unwrap();
        }
        assert!(!meter.has_unknown());
        assert!(
            timeout(Duration::from_millis(10), listener.accept())
                .await
                .is_err()
        );
        assert_eq!(audio.playback_key(), None);
    }

    #[tokio::test]
    async fn provider_errors_do_not_echo_secrets_or_change_the_text() {
        let (listener, settings) = endpoint().await;
        let output = build(&settings, Some("private-key"), SessionMeter::new(None)).unwrap();
        let audio = MockAudio::new();
        let text = REPLY.to_owned();
        let error = format!("private-key {text}");
        let (result, ()) = tokio::join!(
            play_final(output.as_deref(), false, &text, &audio, KEY),
            respond(&listener, 400, "text/plain", error.as_bytes()),
        );
        assert!(matches!(result, Err(ModelError::Transport(detail)) if detail == "HTTP 400"));
        assert_eq!(audio.playback_key(), None);
        assert_eq!(text, REPLY);
    }
}
