mod eot;
mod keyword;
mod openai;

pub use eot::with_eot;

use std::sync::{Arc, Mutex};

use futures::{StreamExt, stream};
use tokio::sync::watch;

use super::{
    Ctx, Input, ModelError, Output, Pcm, ProfileConfig, Speech, SpeechEvent, VoiceGateHint,
    VoiceGateState, exchange::usage::Billing,
};

/// Already-transcribed input bypasses STT. Speech::open accepts only PCM, so
/// passthrough also forwards raw audio unchanged for an audio-capable brain.
pub fn passthrough(text: impl Into<String>) -> SpeechEvent {
    SpeechEvent::Final(text.into())
}

impl SpeechEvent {
    /// The frozen event contract uses SpeechStarted to interrupt local playback.
    #[allow(non_upper_case_globals)]
    pub const BargeIn: Self = Self::SpeechStarted;
}

struct Disabled;
pub(super) struct Passthrough;

impl Speech for Disabled {
    fn open(&self, _: Ctx, _: Input<Pcm>) -> Output<SpeechEvent> {
        stream::empty().boxed()
    }
}

impl Speech for Passthrough {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        capture(ctx, pcm, false, |ctx, pcm, _| {
            futures::stream::unfold(Some((ctx.cancellation_token, pcm)), |state| async move {
                let (cancel, mut pcm) = state?;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Some((Err(ModelError::Cancelled), None)),
                    frame = pcm.next() => {
                        frame.map(|audio| (Ok(SpeechEvent::Audio(audio)), Some((cancel, pcm))))
                    }
                }
            })
            .boxed()
        })
    }
}

/// Attach the companion control to a built-in adapter that uses `capture`.
/// Only an explicitly gated microphone installs a sender. File transcription
/// and ordinary, ungated capture retain their original behavior.
pub fn with_voice_gate(speech: Arc<dyn Speech>) -> Arc<dyn Speech> {
    Arc::new(Controlled {
        speech,
        hints: Mutex::default(),
    })
}

struct Controlled {
    speech: Arc<dyn Speech>,
    hints: Mutex<Option<watch::Sender<keyword::Gate>>>,
}

impl Speech for Controlled {
    fn voice_gate_hint(&self, hint: VoiceGateHint) -> bool {
        let hints = self.hints.lock().unwrap();
        let Some(sender) = hints.as_ref().filter(|tx| !tx.is_closed()) else {
            return false;
        };
        sender.send_modify(|gate| gate.update(hint));
        true
    }

    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        let _ = POLICY.try_with(|slot| {
            if let Some(policy) = slot.borrow_mut().as_mut() {
                // Replacing the sender revokes the previous microphone even
                // if its stream is still draining.
                *self.hints.lock().unwrap() = policy.hints.take();
            }
        });
        self.speech.open(ctx, pcm)
    }
}

pub fn build(
    profile: &ProfileConfig,
    api_key: Option<&str>,
) -> Result<Arc<dyn Speech>, ModelError> {
    bind(profile, api_key, Billing::default())
}

pub(super) fn bind(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    billing: Billing,
) -> Result<Arc<dyn Speech>, ModelError> {
    let speech: Arc<dyn Speech> = match profile.adapter.as_str() {
        "disabled" => return Ok(Arc::new(Disabled)),
        "passthrough" => Arc::new(Passthrough),
        "gemini-live" => {
            Arc::new(super::brain::gemini_live::Live::new(profile, api_key)?.routed(billing, false))
        }
        "openai-realtime" => Arc::new(
            super::wire::realtime::OpenAiRealtime::client(
                profile,
                api_key,
                super::brain::MotorMode::Unspecified,
                true,
            )?
            .routed(billing, false),
        ),
        "openai-transcription" | "openai-transcribe" | "openai-stt" => {
            // A public RoutePlan can change after provider validation.
            if transcription_language(&billing).is_some_and(|tag| !valid_language_tag(tag)) {
                return Err(ModelError::Config(
                    "Invalid transcription language tag".into(),
                ));
            }
            Arc::new(openai::Transcriber::new(profile, api_key, billing)?)
        }
        _ => return Err(ModelError::Config("Unknown speech adapter".into())),
    };
    Ok(with_voice_gate(speech))
}

fn transcription_language(billing: &Billing) -> Option<&str> {
    billing.route()?.transcription_language.as_deref()
}

fn valid_language_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let language = parts.next().unwrap_or_default();
    (2..=8).contains(&language.len())
        && language.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

// Speech::open is shared with streaming duplex adapters. Bind the per-owner
// policy only while constructing a stream, never globally across sessions.
pub type TurnCheck = fn(&[i16]) -> bool;

fn loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    }
}

pub(super) struct CapturePolicy {
    echo: Option<Arc<dyn crate::audio::AudioBackend>>,
    eot: Option<eot::Sidecar>,
    hints: Option<watch::Sender<keyword::Gate>>,
    gate: Option<watch::Receiver<keyword::Gate>>,
    early: usize,
    silence: usize,
    minimum: usize,
    check: Option<TurnCheck>,
    // Only capture() can take restricted PCM and install the local detector.
    restricted: Option<Input<Pcm>>,
    local_only: bool,
}

tokio::task_local! {
    static POLICY: std::cell::RefCell<Option<CapturePolicy>>;
}

pub fn open_controlled(
    speech: &dyn Speech,
    ctx: Ctx,
    pcm: Input<Pcm>,
    config: &crate::control::ControlConfig,
) -> Output<SpeechEvent> {
    open_with_turncheck(speech, ctx, pcm, config, None)
}

/// A local end-of-turn check may extend a pause, never shorten it.
pub fn open_with_turncheck(
    speech: &dyn Speech,
    ctx: Ctx,
    pcm: Input<Pcm>,
    config: &crate::control::ControlConfig,
    check: Option<TurnCheck>,
) -> Output<SpeechEvent> {
    open_microphone(speech, ctx, pcm, config, check, None)
}

pub(crate) fn open_microphone(
    speech: &dyn Speech,
    ctx: Ctx,
    pcm: Input<Pcm>,
    config: &crate::control::ControlConfig,
    check: Option<TurnCheck>,
    echo: Option<Arc<dyn crate::audio::AudioBackend>>,
) -> Output<SpeechEvent> {
    let (hints, gate) = config
        .companion
        .voice_gate
        .then(|| watch::channel(keyword::Gate::default()))
        .unzip();
    let (pcm, restricted) = if config.wake_enabled || gate.is_some() {
        (stream::pending().boxed(), Some(pcm))
    } else {
        (pcm, None)
    };
    let samples = |ms: u64| (ms as usize).saturating_mul(16);
    let policy = CapturePolicy {
        echo,
        early: samples(config.early_asr_ms),
        silence: samples(config.min_silence_ms),
        minimum: samples(config.min_speech_ms),
        check,
        eot: None,
        restricted,
        local_only: config.wake_enabled,
        hints,
        gate,
    };
    POLICY.sync_scope(std::cell::RefCell::new(Some(policy)), || {
        speech.open(ctx, pcm)
    })
}

/// Only built-in live microphone streams outlive the caller's request
/// deadline. Files and third-party Speech implementations keep their context.
pub(super) fn capture(
    mut ctx: Ctx,
    pcm: Input<Pcm>,
    loopback_stt: bool,
    open: impl FnOnce(Ctx, Input<Pcm>, Option<CapturePolicy>) -> Output<SpeechEvent>,
) -> Output<SpeechEvent> {
    let Some(mut policy) = POLICY.try_with(|slot| slot.take()).ok().flatten() else {
        return open(ctx, pcm, None);
    };
    if policy.local_only && !loopback_stt {
        return stream::once(async {
            Err(ModelError::Config(
                "Wake words require local transcription".into(),
            ))
        })
        .boxed();
    }
    let pcm = policy.restricted.take().unwrap_or(pcm);
    // Match the owner's warm dialogue horizon. Cancellation owns capture,
    // and each HTTP upload gets a fresh deadline in BoundedWire.
    ctx.deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(u32::MAX.into());
    keyword::monitor(pcm, policy.gate.clone(), policy.echo.take(), |pcm| {
        open(ctx, pcm, Some(policy))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control::ControlConfig, models::SPEECH_STOP};
    use futures::channel::mpsc::unbounded;
    use tokio::time::{Duration, Instant, advance, timeout};

    fn context() -> Ctx {
        Ctx {
            budget: None,
            memory: Default::default(),
            execution_mode: Default::default(),
            command_origin: None,
            session_id: "microphone".into(),
            generation_id: 1,
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation_token: Default::default(),
        }
    }

    fn gated() -> ControlConfig {
        let mut config = ControlConfig::default();
        config.companion.enabled = true;
        config.companion.voice_gate = true;
        config
    }

    fn passthrough_adapter() -> Arc<dyn Speech> {
        build(&toml::from_str("adapter = 'passthrough'").unwrap(), None).unwrap()
    }

    fn clap() -> Pcm {
        [vec![12000; 320], vec![0; 1920]].concat()
    }

    #[tokio::test(start_paused = true)]
    async fn closed_and_stale_gates_keep_raw_stop_live_and_forward_no_samples() {
        let speech = passthrough_adapter();
        let (mic, pcm) = unbounded();
        let (signal, mut stops) = tokio::sync::mpsc::channel(1);
        let mut events = SPEECH_STOP.sync_scope(signal, || {
            open_controlled(&*speech, context(), pcm.boxed(), &gated())
        });

        // No recognizer polling is needed for a local Stop.
        let mut stop = async || {
            mic.unbounded_send(clap().repeat(3)).unwrap();
            let cue = timeout(VoiceGateHint::RENEWAL, stops.recv()).await.unwrap();
            assert_eq!(cue.unwrap().unwrap(), SpeechEvent::EmergencyStop);
        };
        stop().await;
        assert!(speech.voice_gate_hint(VoiceGateHint::received(true, Instant::now())));
        mic.unbounded_send(vec![42; 320]).unwrap();
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::Audio(vec![42; 320])
        );

        advance(VoiceGateHint::MAX_AGE).await;
        stop().await;
        assert!(
            timeout(Duration::from_millis(1), events.next())
                .await
                .is_err()
        );
        assert!(speech.voice_gate_hint(VoiceGateHint::received(true, Instant::now())));
        assert!(speech.voice_gate_hint(VoiceGateHint::default()));
        mic.unbounded_send(vec![99]).unwrap();
        drop(mic);
        assert!(events.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn renewals_keep_audio_but_reopening_does_not_release_a_stalled_queue() {
        let speech = passthrough_adapter();
        let (mic, pcm) = unbounded();
        let mut events = open_controlled(&*speech, context(), pcm.boxed(), &gated());
        let renew =
            || assert!(speech.voice_gate_hint(VoiceGateHint::received(true, Instant::now())));
        renew();
        mic.unbounded_send(vec![1]).unwrap();
        for _ in 0..5 {
            tokio::time::sleep(VoiceGateHint::RENEWAL).await;
            renew();
        }
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::Audio(vec![1])
        );
        mic.unbounded_send(vec![2]).unwrap();
        mic.unbounded_send(vec![3]).unwrap();
        tokio::time::sleep(VoiceGateHint::RENEWAL).await;
        assert!(speech.voice_gate_hint(VoiceGateHint::default()));
        renew();
        mic.unbounded_send(vec![4]).unwrap();
        drop(mic);
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::Audio(vec![4])
        );
        assert!(events.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn new_capture_starts_closed_and_revokes_the_old_stream_without_resetting_claps() {
        let speech = with_eot(
            passthrough_adapter(),
            Some(&crate::config::SpeechEotConfig {
                enabled: true,
                endpoint: Some("http://127.0.0.1/turn".into()),
                ..Default::default()
            }),
        )
        .unwrap();
        let (mic, pcm) = unbounded();
        let mut first = open_controlled(&*speech, context(), pcm.boxed(), &gated());
        assert!(speech.voice_gate_hint(VoiceGateHint::received(true, Instant::now())));
        mic.unbounded_send(clap().repeat(2)).unwrap();
        assert!(matches!(
            first.next().await.unwrap().unwrap(),
            SpeechEvent::Audio(_)
        ));
        let mut second = open_controlled(
            &*speech,
            context(),
            stream::iter([vec![2]]).boxed(),
            &gated(),
        );
        assert!(second.next().await.is_none());
        mic.unbounded_send(clap()).unwrap();
        drop(mic);
        assert_eq!(
            first.next().await.unwrap().unwrap(),
            SpeechEvent::EmergencyStop
        );
        assert!(first.next().await.is_none());
    }

    #[tokio::test]
    async fn ordinary_capture_is_ungated() {
        let speech = passthrough_adapter();
        let mut events = open_controlled(
            &*speech,
            context(),
            stream::iter([vec![7]]).boxed(),
            &Default::default(),
        );
        assert!(!speech.voice_gate_hint(VoiceGateHint::default()));
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::Audio(vec![7])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_utterance_cannot_start_a_deferred_http_upload() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile: ProfileConfig =
            toml::from_str("adapter='openai-stt'\nmodel='whisper-1'").unwrap();
        profile.endpoint = Some(format!("http://{}/v1", listener.local_addr().unwrap()));
        let speech = build(&profile, None).unwrap();
        let (mic, pcm) = unbounded();
        let mut config = gated();
        config.min_speech_ms = 40;
        config.min_silence_ms = 80;
        config.early_asr_ms = 80;
        let mut events = open_controlled(&*speech, context(), pcm.boxed(), &config);
        assert!(speech.voice_gate_hint(VoiceGateHint::received(true, Instant::now())));
        mic.unbounded_send([vec![3000; 1600], vec![0; 1600]].concat())
            .unwrap();
        // The segmenter runs while the Owner is busy and not polling events.
        tokio::time::sleep(VoiceGateHint::MAX_AGE).await;
        drop(mic);
        assert!(
            timeout(VoiceGateHint::RENEWAL, events.next())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            timeout(VoiceGateHint::RENEWAL, listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn closing_while_waiting_for_a_paid_request_slot_prevents_upload() {
        use crate::models::{CapabilityRole, Catalog, SessionMeter};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = crate::config::ProviderConfig {
            kind: "openai-compat".into(),
            endpoint: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
            model: Some("gpt-4o".into()),
            ..Default::default()
        };
        let route = Catalog::builtin()
            .resolve_provider("stt", &provider, CapabilityRole::Speech)
            .unwrap();
        let pending = Arc::new(tokio::sync::Mutex::new(()));
        let occupied = pending.lock().await;
        let billing = Billing::new(&route, &SessionMeter::new(Some(1)), &pending);
        let mut profile: ProfileConfig = toml::from_str("adapter='openai-stt'").unwrap();
        profile.endpoint = provider.endpoint;
        profile.model = provider.model;
        let speech = bind(&profile, None, billing).unwrap();
        let pcm = stream::iter([[vec![3000; 3200], vec![0; 9600]].concat()]).boxed();
        let mut events = open_controlled(&*speech, context(), pcm, &gated());
        assert!(speech.voice_gate_hint(VoiceGateHint::received(true, Instant::now())));
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            SpeechEvent::SpeechStarted
        );
        assert!(
            timeout(VoiceGateHint::RENEWAL, events.next())
                .await
                .is_err()
        );
        assert!(speech.voice_gate_hint(VoiceGateHint::default()));
        drop(occupied);
        assert!(
            timeout(VoiceGateHint::RENEWAL, events.next())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            timeout(VoiceGateHint::RENEWAL, listener.accept())
                .await
                .is_err()
        );
    }

    #[test]
    fn text_passthrough_preserves_whitespace_and_unicode() {
        assert_eq!(
            passthrough("  你好\n"),
            SpeechEvent::Final("  你好\n".into())
        );
    }
}
