use std::{sync::Arc, time::Duration};

use deskdive::{
    config::{AppConfig, EnvFileStore, ProviderConfig},
    models::{Ctx, ProfileConfig, Speech, SpeechEvent, routing::build_models_for_app, speech},
};
use futures::{StreamExt, TryStreamExt, channel::mpsc::unbounded, stream};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::Instant,
};

const BLOCK: usize = 320;
const PAUSE: usize = 20 * BLOCK;

fn context() -> Ctx {
    Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: "mic".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    }
}

async fn local_base() -> (Arc<dyn Speech>, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = ProfileConfig {
        adapter: "openai-stt".into(),
        model: Some("base".into()),
        endpoint: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
        api_key_env: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
        timeout_secs: None,
        vision_max_edge: None,
        ..Default::default()
    };
    (speech::build(&profile, None).unwrap(), listener)
}

fn speech_config(endpoint: String, language: Option<&str>) -> AppConfig {
    let mut app = AppConfig::default();
    app.ui.locale = Some("de".into());
    app.routing.speech = "voice".into();
    app.providers.insert(
        "voice".into(),
        ProviderConfig {
            kind: "whisper".into(),
            model: Some("base".into()),
            endpoint: Some(endpoint),
            transcription_language: language.map(str::to_owned),
            ..Default::default()
        },
    );
    app
}

async fn routed_base(language: Option<&str>) -> (Arc<dyn Speech>, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = speech_config(
        format!("http://{}/v1", listener.local_addr().unwrap()),
        language,
    );
    let models = build_models_for_app(&app, &EnvFileStore::new("unused")).unwrap();
    (models.speech, listener)
}

async fn reply(listener: &TcpListener, streaming: bool, status: &str, json: &str) -> Vec<i16> {
    reply_with_language(listener, streaming, None, status, json).await
}

async fn reply_with_language(
    listener: &TcpListener,
    streaming: bool,
    language: Option<&str>,
    status: &str,
    json: &str,
) -> Vec<i16> {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut header = String::new();
    while !header.ends_with("\r\n\r\n") {
        assert_ne!(socket.read_line(&mut header).await.unwrap(), 0);
    }
    assert!(header.starts_with("POST /v1/audio/transcriptions "));
    let size = header
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; size];
    socket.read_exact(&mut body).await.unwrap();
    let start = body.windows(4).position(|w| w == b"RIFF").unwrap();
    let fields = std::str::from_utf8(&body[..start]).unwrap();
    assert!(fields.contains("name=\"model\"\r\n\r\nbase\r\n"));
    assert_eq!(
        fields.matches("name=\"language\"").count(),
        usize::from(language.is_some())
    );
    if let Some(tag) = language {
        assert!(fields.contains(&format!("name=\"language\"\r\n\r\n{tag}\r\n")));
    }
    if streaming {
        assert!(fields.contains("name=\"stream\"\r\n\r\ntrue\r\n"));
    } else {
        assert!(!fields.contains("name=\"stream\""));
    }
    let mime = if json.starts_with("data:") {
        "text/event-stream"
    } else {
        "application/json"
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
    socket
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
    let wav = &body[start..];
    let len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
    wav[44..44 + len]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&s| i16::from_le_bytes(s))
        .collect()
}

// Three tones with a combined RMS of 189 and a peak of 441, as on the MacBook mic.
fn ambient() -> Vec<i16> {
    (0..BLOCK)
        .map(|i| {
            let t = std::f64::consts::TAU * i as f64 / BLOCK as f64;
            (207.0 * (3.0 * t).cos() + 143.0 * (7.0 * t).cos() + 91.0 * (31.0 * t).cos()).round()
                as i16
        })
        .collect()
}

fn speech_clip() -> Vec<i16> {
    (0..BLOCK * 12)
        .map(|i| (4417.0 * (std::f64::consts::TAU * i as f64 / 80.0).cos()).round() as i16)
        .collect()
}

#[tokio::test]
async fn cold_start_at_502_rms_stays_idle_for_a_minute_then_detects_speech() {
    let (stt, listener) = local_base().await;
    let noise: Vec<_> = ambient()
        .iter()
        .map(|&s| (f32::from(s) * 2.65).round() as i16)
        .collect();
    let minute = noise.repeat(60 * 50);
    let mut idle = stt.open(context(), stream::iter([minute.clone()]).boxed());
    tokio::select! {
        event = idle.try_next() => assert_eq!(event.unwrap(), None),
        _ = listener.accept() => panic!("ambient noise triggered an upload"),
    }

    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"hello"}"#).await });
    let voice = speech_clip();
    let pcm = stream::iter([minute, voice.clone(), noise.repeat(20)]).chain(stream::pending());
    let events = stt
        .open(context(), pcm.boxed())
        .take(3)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(events, transcript("hello"));
    let wav = server.await.unwrap();
    assert!(wav.len() <= 3 * BLOCK + voice.len() + PAUSE);
    assert!(wav.ends_with(&[voice, noise.repeat(20)].concat()));
}

#[tokio::test]
async fn noisy_mic_uploads_after_400_ms_and_stays_idle_without_eof() {
    let (stt, listener) = local_base().await;
    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"hello"}"#).await });
    let (mic, pcm) = unbounded();
    let mut events = stt.open(context(), pcm.boxed());
    let noise = ambient();
    let attack = vec![300; BLOCK];
    let voice = speech_clip();
    mic.unbounded_send(noise.repeat(50)).unwrap();
    mic.unbounded_send(attack.clone()).unwrap();
    mic.unbounded_send(voice[..BLOCK].to_vec()).unwrap();
    mic.unbounded_send(voice[BLOCK..2 * BLOCK].to_vec())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    mic.unbounded_send(voice[2 * BLOCK..].to_vec()).unwrap();
    mic.unbounded_send(noise.repeat(20)).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final("hello".into()))
    );
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechEnded)
    );
    let wav = server.await.unwrap();
    assert!(wav.ends_with(&[attack, voice, noise.repeat(20)].concat()));
    assert!(wav.len() <= (3 + 12) * BLOCK + PAUSE);
    mic.unbounded_send(noise.repeat(100)).unwrap();
    drop(mic);
    assert_eq!(events.try_next().await.unwrap(), None);
}

#[tokio::test]
async fn ambient_and_one_loud_block_do_not_interrupt_a_turn() {
    let (stt, _listener) = local_base().await;
    let noise = ambient();
    let pcm = stream::iter([noise.repeat(25), vec![4417; BLOCK], noise.repeat(25)]);
    let mut events = stt.open(context(), pcm.boxed());
    assert_eq!(events.try_next().await.unwrap(), None);
}

#[tokio::test]
async fn packet_size_does_not_turn_a_single_spike_into_speech_or_clip_a_short_burst() {
    let noise = ambient();
    let burst = [vec![1, 2, 1024], vec![0; PAUSE]].concat();
    let clip = [
        noise.repeat(25),
        vec![4417; BLOCK],
        noise.repeat(25),
        vec![0; BLOCK],
        burst.clone(),
    ]
    .concat();
    for size in [320, 160, 113] {
        let (stt, listener) = local_base().await;
        let server =
            tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"go"}"#).await });
        let frames: Vec<_> = clip.chunks(size).map(<[_]>::to_vec).collect();
        let mut events = stt.open(context(), stream::iter(frames).boxed());
        for event in transcript("go") {
            assert_eq!(events.try_next().await.unwrap(), Some(event));
        }
        let wav = server.await.unwrap();
        assert_eq!(wav.len(), burst.len(), "packet size {size}");
        assert_eq!(wav, burst);
        assert_eq!(events.try_next().await.unwrap(), None);
    }
}

#[tokio::test]
async fn learned_floor_rejects_a_rise_in_noise_but_holds_quieter_speech() {
    let (stt, listener) = local_base().await;
    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"hello"}"#).await });
    // At a floor near 300, 750 is too low to start a turn but loud enough
    // to sustain one, even after a second of much louder speech.
    let voice = [vec![2200; 50 * BLOCK], vec![750; 25 * BLOCK]].concat();
    let pcm = stream::iter([
        vec![300; 60 * BLOCK],
        vec![750; 2 * BLOCK],
        vec![300; 30 * BLOCK],
        voice.clone(),
        vec![300; PAUSE],
    ])
    .chain(stream::pending());
    let events = stt
        .open(context(), pcm.boxed())
        .take(3)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(events, transcript("hello"));
    let wav = server.await.unwrap();
    assert!(wav.ends_with(&[voice, vec![300; PAUSE]].concat()));
    assert!(wav.len() <= (3 + 75) * BLOCK + PAUSE);
}

fn transcript(text: &str) -> [SpeechEvent; 3] {
    [
        SpeechEvent::SpeechStarted,
        SpeechEvent::Final(text.into()),
        SpeechEvent::SpeechEnded,
    ]
}

#[tokio::test]
async fn short_burst_on_digital_silence_keeps_its_attack_and_does_not_restart_on_noise() {
    let (stt, listener) = local_base().await;
    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"go"}"#).await });
    let (mic, pcm) = unbounded();
    let mut events = stt.open(context(), pcm.boxed());
    // The same input as whisper_flushes_at_a_pause_without_waiting_for_microphone_eof,
    // with the burst and its zero padding delivered in one frame.
    let clip = [vec![0; BLOCK], vec![1, 2, 1024], vec![0; PAUSE]].concat();
    mic.unbounded_send(clip).unwrap();
    for event in transcript("go") {
        assert_eq!(events.try_next().await.unwrap(), Some(event));
    }
    let wav = server.await.unwrap();
    assert_eq!(&wav[..3], &[1, 2, 1024]);
    assert_eq!(&wav[3..], &[0; PAUSE]);
    mic.unbounded_send(ambient().repeat(50)).unwrap();
    drop(mic);
    assert_eq!(events.try_next().await.unwrap(), None);
}

#[tokio::test]
async fn continuous_speech_flushes_at_30_seconds_and_the_partial_block_at_eof() {
    let (stt, listener) = local_base().await;
    let server = tokio::spawn(async move {
        let first = reply(&listener, true, "200 OK", r#"{"text":"long"}"#).await;
        let tail = reply(&listener, true, "200 OK", r#"{"text":"end"}"#).await;
        (first, tail)
    });
    let limit = 30 * 16_000;
    let (mic, pcm) = unbounded();
    let mut events = stt.open(context(), pcm.boxed());
    mic.unbounded_send(vec![1024; 17]).unwrap();
    mic.unbounded_send([vec![1024; limit - 17], vec![400; 17]].concat())
        .unwrap();
    for event in transcript("long") {
        assert_eq!(events.try_next().await.unwrap(), Some(event));
    }
    drop(mic);
    let rest = events.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(
        rest,
        [SpeechEvent::Final("end".into()), SpeechEvent::SpeechEnded]
    );
    let (first, tail) = server.await.unwrap();
    assert_eq!(first, vec![1024; limit]);
    assert_eq!(tail, [400; 17]);
}

#[tokio::test]
async fn rollover_keeps_quieter_speech_without_a_second_start() {
    let (stt, listener) = local_base().await;
    let server = tokio::spawn(async move {
        let first = reply(&listener, true, "200 OK", r#"{"text":"first"}"#).await;
        let second = reply(&listener, true, "200 OK", r#"{"text":"tail"}"#).await;
        (first, second)
    });
    let pcm = stream::iter([vec![1024; 480_000], vec![400; 8_000], vec![0; PAUSE]])
        .chain(stream::pending());
    let events = stt
        .open(context(), pcm.boxed())
        .take(5)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        events,
        [
            SpeechEvent::SpeechStarted,
            SpeechEvent::Final("first".into()),
            SpeechEvent::SpeechEnded,
            SpeechEvent::Final("tail".into()),
            SpeechEvent::SpeechEnded,
        ]
    );
    let (first, second) = server.await.unwrap();
    assert_eq!(first, vec![1024; 480_000]);
    assert_eq!(second, [vec![400; 8_000], vec![0; PAUSE]].concat());
}

#[tokio::test]
async fn a_pause_across_rollover_does_not_upload_a_silence_only_wav() {
    let (stt, listener) = local_base().await;
    let server = tokio::spawn(async move {
        let wav = reply(&listener, true, "200 OK", r#"{"text":"done"}"#).await;
        (listener, wav)
    });
    let pcm = stream::iter([vec![1024; 480_000 - PAUSE / 2], vec![0; PAUSE]]);
    let mut events = stt.open(context(), pcm.boxed());
    for event in transcript("done") {
        assert_eq!(events.try_next().await.unwrap(), Some(event));
    }
    let (listener, wav) = server.await.unwrap();
    assert_eq!(wav.len(), 480_000);
    tokio::select! {
        event = events.try_next() => assert_eq!(event.unwrap(), None),
        _ = listener.accept() => panic!("the second half of the pause triggered an upload"),
    }
}

#[test]
fn binding_rejects_malformed_transcription_language_on_a_resolved_route() {
    use deskdive::models::{Catalog, ModelError, RoutePlan, SpeechPlan};

    let app = speech_config("http://127.0.0.1/v1".into(), None);
    let mut plan = RoutePlan::resolve(&app, &Catalog::builtin()).unwrap();
    for tag in ["", " ", "en--US", "en US", "en\r\nextra", "1n", "en_US"] {
        let SpeechPlan::Remote(route) = &mut plan.speech else {
            panic!("expected a transcription route");
        };
        route.transcription_language = Some(tag.into());
        assert!(matches!(
            plan.bind(&app, &EnvFileStore::new("unused"), None),
            Err(ModelError::Config(_))
        ));
    }
}

#[tokio::test]
async fn transcription_language_is_independent_of_ui_locale_on_stream_and_retry() {
    for language in [None, Some("pt-BR")] {
        let (stt, listener) = routed_base(language).await;
        let server = async {
            let first = reply_with_language(
                &listener,
                true,
                language,
                "422 Unprocessable Content",
                r#"{"error":"unsupported stream"}"#,
            )
            .await;
            let retry =
                reply_with_language(&listener, false, language, "200 OK", r#"{"text":"one"}"#)
                    .await;
            assert_eq!(first, retry);
        };
        let events = stt.open(context(), stream::iter([speech_clip()]).boxed());
        let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, events.try_collect::<Vec<_>>())
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), transcript("one"));
    }
}

#[tokio::test]
async fn base_retries_the_same_wav_and_remembers_only_the_successful_fallback() {
    for status in [
        "400 Bad Request",
        "422 Unprocessable Content",
        "501 Not Implemented",
    ] {
        let (stt, listener) = local_base().await;
        let server = tokio::spawn(async move {
            let first = reply(&listener, true, status, r#"{"error":"unsupported stream"}"#).await;
            let retry = reply(&listener, false, "200 OK", r#"{"text":"one"}"#).await;
            let second = reply(&listener, false, "200 OK", r#"{"text":"two"}"#).await;
            assert_eq!(first, retry);
            assert_eq!(first, [1024]);
            assert_eq!(second, [-1024]);
        });
        for (sample, text) in [(1024, "one"), (-1024, "two")] {
            let events = stt
                .open(context(), stream::iter([vec![sample]]).boxed())
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            assert_eq!(events, transcript(text));
        }
        server.await.unwrap();
    }
}

#[tokio::test]
async fn base_accepts_plain_json_without_retry_or_disabling_streaming() {
    let (stt, listener) = local_base().await;
    let server = tokio::spawn(async move {
        reply(&listener, true, "200 OK", r#"{"text": "one"}"#).await;
        reply(&listener, true, "200 OK", r#"{"text": "two"}"#).await;
    });
    let pcm = stream::iter([vec![1024; 2 * BLOCK], vec![0; PAUSE], vec![2048]]);
    let events = stt
        .open(context(), pcm.boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(events, [transcript("one"), transcript("two")].concat());
    server.await.unwrap();
}

#[tokio::test]
async fn short_100ms_warm_up_at_502_rms_segments_speech_at_400ms_pause() {
    let (stt, listener) = local_base().await;
    let noise: Vec<_> = ambient()
        .iter()
        .map(|&s| (f32::from(s) * 2.65).round() as i16)
        .collect();
    let warm_up = noise.repeat(5); // 100 ms at ~502 RMS
    let short_speech = vec![2200; 2 * BLOCK]; // 40 ms
    let trailing = noise.repeat(25); // 500 ms at ~502 RMS
    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"quick"}"#).await });
    let pcm = stream::iter([warm_up, short_speech.clone(), trailing]).chain(stream::pending());
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        stt.open(context(), pcm.boxed())
            .take(3)
            .try_collect::<Vec<_>>(),
    )
    .await
    .expect("VAD must release on 502 RMS noise within 400ms instead of hitting 30s limit")
    .unwrap();
    assert_eq!(events, transcript("quick"));
    let wav = server.await.unwrap();
    assert!(wav.len() <= 3 * BLOCK + short_speech.len() + PAUSE + 5 * BLOCK);
}

#[tokio::test]
async fn speculative_pause_retracts_on_resume_and_only_commits_after_600ms() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let mut events =
        speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &Default::default());
    let before = vec![110; 1_600];
    let first = vec![2100; 3200];
    mic.unbounded_send([before.clone(), first.clone(), vec![0; 3999]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    tokio::select! {
        _ = listener.accept() => panic!("premature upload"),
        _ = events.next() => panic!("premature event"),
        _ = tokio::time::sleep(Duration::from_millis(25)) => {}
    }
    mic.unbounded_send(vec![0]).unwrap();
    let (wav, early) = tokio::join!(
        reply(&listener, true, "200 OK", r#"{"text":"discard"}"#),
        events.try_next()
    );
    assert!(wav.starts_with(&[before, first].concat()));
    assert_eq!(early.unwrap(), Some(SpeechEvent::Partial("discard".into())));
    mic.unbounded_send([vec![2300; 3200], vec![0; 4000]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Partial(String::new()))
    );
    let (wav, early) = tokio::join!(
        reply(&listener, true, "200 OK", r#"{"text":"whole"}"#),
        events.try_next()
    );
    assert!(wav.contains(&2100) && wav.contains(&2300));
    assert_eq!(early.unwrap(), Some(SpeechEvent::Partial("whole".into())));
    mic.unbounded_send(vec![0; 5599]).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), events.next())
            .await
            .is_err()
    );
    mic.unbounded_send(vec![0]).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final("whole".into()))
    );
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechEnded)
    );
}

#[tokio::test]
async fn stalled_upload_neither_stalls_capture_nor_survives_resumption() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let (observed, mut frames) = unbounded();
    let pcm = pcm.inspect(move |_| observed.unbounded_send(()).unwrap());
    let mut events =
        speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &Default::default());
    mic.unbounded_send([vec![2300; 3200], vec![0; 4000]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let (mut socket, _) = tokio::select! {
        result=listener.accept()=>result.unwrap(),
        event=events.next()=>panic!("unexpected {event:?}"),
    };
    frames.next().await.unwrap();
    mic.unbounded_send(vec![2300; 3200]).unwrap();
    tokio::time::timeout(Duration::from_secs(1), frames.next())
        .await
        .expect("capture stalled behind ASR")
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Partial(String::new()))
    );
    let mut body = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), socket.read_to_end(&mut body))
        .await
        .expect("stale ASR still connected")
        .unwrap();
}

#[tokio::test]
async fn turncheck_can_extend_configured_silence_without_another_upload() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let cfg = deskdive::control::ControlConfig {
        min_silence_ms: 350,
        ..Default::default()
    };
    let mut events = speech::open_with_turncheck(
        stt.as_ref(),
        context(),
        pcm.boxed(),
        &cfg,
        Some(|samples| samples.ends_with(&[0; 6400])),
    );
    mic.unbounded_send([vec![2400; 3200], vec![0; 5600]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let (_, partial) = tokio::join!(
        reply(&listener, true, "200 OK", r#"{"text":"one"}"#),
        events.try_next()
    );
    assert_eq!(partial.unwrap(), Some(SpeechEvent::Partial("one".into())));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), events.next())
            .await
            .is_err()
    );
    mic.unbounded_send(vec![0; 960]).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final("one".into()))
    );
}

#[tokio::test]
async fn controlled_short_noise_stays_silent_and_wake_never_feeds_a_cloud_recognizer() {
    let (local, listener) = local_base().await;
    let pcm = stream::iter([vec![2300; 1280], vec![0; 9600]]).boxed();
    let mut events = speech::open_controlled(local.as_ref(), context(), pcm, &Default::default());
    tokio::select! {
        event=events.try_next()=>assert_eq!(event.unwrap(),None),
        _=listener.accept()=>panic!("short noise uploaded"),
    }
    let app = speech_config("https://cloud.invalid/v1".into(), Some("en"));
    let remote = build_models_for_app(&app, &EnvFileStore::new("unused"))
        .unwrap()
        .speech;
    let config = deskdive::control::ControlConfig {
        wake_enabled: true,
        wake_words: vec!["Dive".into()],
        ..Default::default()
    };
    let pcm = stream::poll_fn(|_| panic!("remote recognizer read ungated PCM")).boxed();
    assert!(matches!(
        speech::open_controlled(remote.as_ref(), context(), pcm, &config)
            .next()
            .await,
        Some(Err(deskdive::models::ModelError::Config(_)))
    ));
}

#[path = "control_support.rs"]
pub mod support;

async fn reviewing(
    early_asr_ms: u64,
) -> (
    deskdive::control::ControlHandle,
    Arc<support::Harness>,
    TcpListener,
) {
    use deskdive::{
        control::*,
        models::{ModelBundle, ModelCapabilities, NoopDecider},
    };
    let (stt, listener) = local_base().await;
    let io = Arc::new(support::Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = start_control(
        ControlConfig {
            early_asr_ms,
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..support::config()
        },
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            speech: stt,
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    control
        .submit(
            support::envelope(&status),
            Update::Ready(Action::Key {
                chord: vec!["Shift".into(), "Delete".into()],
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Reviewing
    );
    (control, io, listener)
}

#[tokio::test]
async fn review_cancel_is_local_at_250ms_even_when_wake_is_required() {
    use deskdive::control::SessionState;
    let (control, io, listener) = reviewing(250).await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send([vec![2200; 3200], vec![0; 4000]].concat())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        reply(&listener, true, "200 OK", r#"{"text":"Dive, cancel."}"#).await;
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.brains.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[tokio::test]
async fn microphone_eof_does_not_promote_a_speculative_command() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let mut events =
        speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &Default::default());
    mic.unbounded_send([vec![2100; 3200], vec![0; 4000]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let (_, partial) = tokio::join!(
        reply(
            &listener,
            true,
            "200 OK",
            r#"{"text":"remember unfinished"}"#
        ),
        events.try_next()
    );
    assert_eq!(
        partial.unwrap(),
        Some(SpeechEvent::Partial("remember unfinished".into()))
    );
    drop(mic);
    while let Some(event) = events.try_next().await.unwrap() {
        assert!(
            !matches!(event, SpeechEvent::Final(_)),
            "unexpected commit at EOF"
        );
    }
}

#[tokio::test]
async fn live_rollover_preserves_the_tail_and_commits_only_at_a_pause() {
    for (tail, pause) in [(3200, true), (0, true), (3200, false)] {
        let (stt, listener) = local_base().await;
        let mut ctx = context();
        ctx.deadline = Instant::now() + Duration::from_millis(10);
        let (mic, pcm) = unbounded();
        let config = deskdive::control::ControlConfig {
            early_asr_ms: 600,
            ..Default::default()
        };
        let mut events = speech::open_controlled(stt.as_ref(), ctx, pcm.boxed(), &config);
        tokio::time::sleep(Duration::from_millis(20)).await;
        for _ in 0..1500 {
            mic.unbounded_send(vec![2200; BLOCK]).unwrap();
        }
        assert_eq!(
            events.try_next().await.unwrap(),
            Some(SpeechEvent::SpeechStarted)
        );
        let server = async {
            let wav = reply(&listener, true, "200 OK", r#"{"text":"first"}"#).await;
            assert_eq!(wav, vec![2200; 480_000]);
            mic.unbounded_send(vec![1800; tail]).unwrap();
            if pause {
                mic.unbounded_send(vec![0; 9600]).unwrap();
                if tail != 0 {
                    let wav = reply(&listener, true, "200 OK", r#"{"text":"second"}"#).await;
                    assert_eq!(wav, [vec![1800; tail], vec![0; 9600]].concat());
                }
            }
            drop(mic);
        };
        let (_, result) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(server, events.try_collect::<Vec<_>>())
        })
        .await
        .unwrap();
        let result = result.unwrap();
        if pause {
            let expected = if tail == 0 { "first" } else { "first second" };
            assert_eq!(
                result,
                [
                    SpeechEvent::Final(expected.into()),
                    SpeechEvent::SpeechEnded
                ]
            );
        } else {
            assert!(!result.iter().any(|e| matches!(e, SpeechEvent::Final(_))));
        }
    }
}

#[tokio::test]
async fn live_deltas_produce_one_latest_preview_and_one_final() {
    let language = Some("zh-Hant");
    let (stt, listener) = routed_base(language).await;
    let (mic, pcm) = unbounded();
    let mut events =
        speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &Default::default());
    mic.unbounded_send([vec![2200; 3200], vec![0; 4000]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let mut sse = "data: {\"type\":\"transcript.text.delta\",\"delta\":\"词\"}\n\n".repeat(800);
    let text = "词".repeat(800);
    sse.push_str(&format!(
        "data: {{\"type\":\"transcript.text.done\",\"text\":\"{text}\"}}\n\n"
    ));
    let (_, event) = tokio::join!(
        reply_with_language(&listener, true, language, "200 OK", &sse),
        events.try_next()
    );
    assert!(
        matches!(event.unwrap(),Some(SpeechEvent::Partial(ref s)) if s.ends_with('词') && s.chars().count()<=512)
    );
    mic.unbounded_send(vec![0; 5600]).unwrap();
    drop(mic);
    assert_eq!(
        events.try_collect::<Vec<_>>().await.unwrap(),
        [SpeechEvent::Final(text), SpeechEvent::SpeechEnded]
    );
}

#[tokio::test]
async fn raw_pcm_stop_is_a_distinct_event_without_an_owner() {
    let (stt, _listener) = routed_base(Some("en")).await;
    let clap = [vec![12000; 320], vec![0; 1920]].concat();
    let pcm = stream::iter([clap.repeat(3)]).boxed();
    let mut events = speech::open_controlled(stt.as_ref(), context(), pcm, &Default::default());
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::EmergencyStop)
    );
}

#[tokio::test]
async fn local_stop_preempts_a_stalled_committed_upload() {
    use deskdive::control::SessionState;
    let (control, io, listener) = reviewing(600).await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send([vec![2400; 3200], vec![0; 9600]].concat())
        .unwrap();
    let (_stalled, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let clap = [vec![12000; 320], vec![0; 1920]].concat();
    mic.unbounded_send(clap.repeat(2)).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Reviewing
    );
    mic.unbounded_send(clap[..77].to_vec()).unwrap();
    mic.unbounded_send(clap[77..].to_vec()).unwrap();
    tokio::time::timeout(Duration::from_millis(500), async {
        while control.status().await.unwrap().state != SessionState::Terminated {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.brains.lock().unwrap().is_empty());
}

async fn sidecar_request(listener: &TcpListener) -> (tokio::net::TcpStream, Vec<u8>) {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
    }
    assert!(headers.starts_with("POST /turn HTTP"));
    assert!(headers.contains("content-length: 256000\r\n"));
    assert!(headers.contains("content-type: application/octet-stream"));
    assert!(!headers.contains("authorization:"));
    assert!(!headers.contains("language"));
    let mut bytes = vec![0; 256_000];
    socket.read_exact(&mut bytes).await.unwrap();
    (socket.into_inner(), bytes)
}

#[tokio::test]
async fn smart_turn_extends_only_below_threshold_and_falls_back_on_failure() {
    let language = Some("es-419");
    for response in [Some("0.7"), Some("0.69"), Some("2"), None] {
        let (stt, listener) = routed_base(language).await;
        let sidecar = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = deskdive::config::SpeechEotConfig {
            enabled: true,
            endpoint: Some(format!("http://{}/turn", sidecar.local_addr().unwrap())),
            threshold: Some(0.7),
            timeout_ms: Some(150),
        };
        let stt = speech::with_eot(stt, Some(&settings)).unwrap();
        let (mic, pcm) = unbounded();
        let cfg = deskdive::control::ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            early_asr_ms: 600,
            ..Default::default()
        };
        let mut events = speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &cfg);
        mic.unbounded_send([vec![-2200; 3200], vec![0; 9600]].concat())
            .unwrap();
        assert_eq!(
            events.try_next().await.unwrap(),
            Some(SpeechEvent::SpeechStarted)
        );
        let server = async {
            let (mut socket, bytes) = sidecar_request(&sidecar).await;
            assert!(bytes[..2 * (128_000 - 12_800)].iter().all(|&b| b == 0));
            assert_eq!(
                &bytes[2 * (128_000 - 12_800)..2 * (128_000 - 9600)],
                (-2200i16).to_le_bytes().repeat(3200)
            );
            assert!(bytes[2 * (128_000 - 9600)..].iter().all(|&b| b == 0));
            if let Some(p) = response {
                let body = format!("{{\"probability\":{p}}}");
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            if response == Some("0.69") {
                assert!(
                    tokio::time::timeout(Duration::from_millis(40), listener.accept())
                        .await
                        .is_err()
                );
                mic.unbounded_send(vec![0; 9600]).unwrap();
            }
            reply_with_language(
                &listener,
                true,
                language,
                "200 OK",
                r#"{"text":"Dive, hello"}"#,
            )
            .await;
        };
        let (_, event) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(server, events.try_next())
        })
        .await
        .unwrap();
        assert_eq!(
            event.unwrap(),
            Some(SpeechEvent::Final("Dive, hello".into()))
        );
    }
}
