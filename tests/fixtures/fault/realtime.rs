//! OpenAI Realtime loopback. All images are read from actual WS JSON items.
use super::listen;
use crate::support::Harness;
use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    config::{AppConfig, EnvFileStore},
    control::{self, SessionEvent, SessionState},
    desktop::{InputKind, NormPoint, Observation, PointerState, Rect},
    models::routing::build_models_for_app,
};
use futures::{SinkExt, StreamExt};
use image::{RgbImage, Rgba, RgbaImage};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

type Socket = WebSocketStream<TcpStream>;

pub fn config(listener: &TcpListener, edge: u32, seconds: u64) -> String {
    format!(
        r#"version=1
[routing]
brain="peer"
speech="disabled"
[providers.peer]
kind="vllm-omni"
protocol="openai-realtime"
endpoint="ws://{}/v1"
model="vision"
vision_max_edge={edge}
[control]
model_timeout_secs={seconds}
conversational_pointing=true
"#,
        listener.local_addr().unwrap()
    )
}

async fn send(ws: &mut Socket, value: Value) {
    ws.send(Message::text(value.to_string())).await.unwrap();
}

async fn read(ws: &mut Socket) -> Value {
    let msg = ws.next().await.unwrap().unwrap();
    serde_json::from_slice(&msg.into_data()).unwrap()
}

async fn accept(peer: &TcpListener) -> Socket {
    let mut ws = accept_async(peer.accept().await.unwrap().0).await.unwrap();
    send(&mut ws, json!({"type":"session.created"})).await;
    let update = read(&mut ws).await;
    assert_eq!(update["type"], "session.update");
    send(
        &mut ws,
        json!({"type":"session.updated","session":update["session"]}),
    )
    .await;
    ws
}

pub async fn failure(listener: &TcpListener, drop_stream: bool) {
    let mut ws = accept(listener).await;
    while read(&mut ws).await["type"] != "response.create" {}
    send(
        &mut ws,
        json!({"type":"response.created","response":{"id":"C3_PRIVATE_ws"}}),
    )
    .await;
    if drop_stream {
        send(
            &mut ws,
            json!({
                "type":"response.output_text.delta",
                "response_id":"C3_PRIVATE_ws", "delta":"partial"
            }),
        )
        .await;
    } else {
        // Keep the socket open until the real turn deadline fires.
        while let Some(Ok(packet)) = ws.next().await {
            if packet.is_close() {
                break;
            }
        }
    }
}

struct Frame {
    rgb: RgbImage,
    bytes: Vec<u8>,
    b64: usize,
}

fn decode(item: &Value) -> Frame {
    assert_eq!(item["type"], "conversation.item.create");
    let content = &item["item"]["content"][0];
    assert_eq!(content["type"], "input_image");
    let data = content["image_url"]
        .as_str()
        .unwrap()
        .strip_prefix("data:image/jpeg;base64,")
        .unwrap();
    assert!(data.len() <= 262_144);
    let bytes = STANDARD.decode(data).unwrap();
    let rgb = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
        .unwrap()
        .into_rgb8();
    Frame {
        rgb,
        bytes,
        b64: data.len(),
    }
}

// The marker includes its white rim. Ignore JPEG ringing below 64/255 on
// every channel. Report the longest mask extent and the displacement of the
// unweighted mask centroid from the normalized aim (0.5, 0.5).
fn measure(clean: &RgbImage, marked: &RgbImage) -> (u32, f64, f64) {
    fn luminance(pixel: &image::Rgb<u8>) -> f64 {
        let [r, g, b] = pixel.0.map(|v| {
            let x = f64::from(v) / 255.;
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }
    let (w, h) = clean.dimensions();
    assert_eq!((w, h), marked.dimensions());
    let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
    let (mut sx, mut sy, mut n) = (0., 0., 0.);
    let (mut fg, mut bg) = (0., 0.);
    for (x, y, after) in marked.enumerate_pixels() {
        let before = clean.get_pixel(x, y);
        if after
            .0
            .into_iter()
            .zip(before.0)
            .any(|(a, b)| a.abs_diff(b) >= 64)
        {
            left = left.min(x);
            top = top.min(y);
            right = right.max(x);
            bottom = bottom.max(y);
            sx += f64::from(x);
            sy += f64::from(y);
            n += 1.;
            fg += luminance(after);
            bg += luminance(before);
        }
    }
    assert!(n > 0., "no visible marker pixels");
    let offset = (sx / n - f64::from(w - 1) / 2.).hypot(sy / n - f64::from(h - 1) / 2.);
    let contrast = (fg / n + 0.05) / (bg / n + 0.05);
    ((right - left).max(bottom - top) + 1, offset, contrast)
}

async fn cancel(ws: &mut Socket, owner: &control::ControlHandle, io: &Harness) {
    let old = owner.status().await.unwrap().generation_id;
    let text = json!({
        "type":"function_call","name":"text","call_id":"late",
        "arguments":json!({"text":"obsolete"}).to_string()
    });
    send(
        ws,
        json!({
            "type":"response.function_call_arguments.done", "response_id":"old",
            "name":"text", "call_id":"late", "arguments":text["arguments"]
        }),
    )
    .await;
    send(ws, json!({"type":"input_audio_buffer.speech_started"})).await;
    assert_eq!(
        read(ws).await,
        json!({"type":"response.cancel","response_id":"old"})
    );
    assert!(owner.status().await.unwrap().generation_id > old);
    // A late successful completion must not release the buffered action.
    send(
        ws,
        json!({
            "type":"response.done",
            "response":{"id":"old","status":"completed","output":[text]}
        }),
    )
    .await;
    send(
        ws,
        json!({"type":"response.created","response":{"id":"fresh"}}),
    )
    .await;
    send(
        ws,
        json!({"type":"response.done","response":{"id":"fresh","status":"completed","output":[
            {"type":"function_call","name":"stop","call_id":"stop","arguments":"{}"}
        ]}}),
    )
    .await;
    while owner.status().await.unwrap().state != SessionState::Terminated {
        tokio::task::yield_now().await;
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

async fn sample(edge: u32, width: u32, height: u32) -> Value {
    let listener = listen().await;
    let cfg = AppConfig::from_toml_str(&config(&listener, edge, 180)).unwrap();
    let root = tempfile::tempdir().unwrap();
    let models = build_models_for_app(&cfg, &EnvFileStore::new(root.path().join("env"))).unwrap();
    let brain = models.brain.clone();
    let io = Arc::new(Harness::default());
    let point = NormPoint { x: 0.5, y: 0.5 };
    io.observations.lock().unwrap().push_back(Observation {
        observation_id: 1,
        captured_at: Instant::now(),
        bounds: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
        frame: Arc::new(RgbaImage::from_pixel(
            width,
            height,
            Rgba([48, 48, 48, 255]),
        )),
        monitors: vec![],
        active_window: None,
        pointer: Some(PointerState {
            point,
            left: false,
            right: false,
            scroll: 0,
        }),
    });
    let owner = control::start_control(
        control::ControlConfig::from(&cfg),
        io.clone(),
        io.clone(),
        None,
        models,
    )
    .await
    .unwrap();
    let mut events = owner.events().await.unwrap();
    owner.command("describe this".into()).await.unwrap();
    let mut ws = accept(&listener).await;
    let mut first = None;
    loop {
        let item = read(&mut ws).await;
        if item["type"] == "response.create" {
            break;
        }
        if item["item"]["content"][0]["type"] == "input_image" {
            assert!(first.replace(item).is_none());
        }
    }
    let first = match first {
        Some(item) => item,
        None => read(&mut ws).await,
    };
    send(
        &mut ws,
        json!({"type":"response.created","response":{"id":"old"}}),
    )
    .await;
    send(
        &mut ws,
        json!({"type":"response.output_text.delta","response_id":"old","delta":"working"}),
    )
    .await;
    loop {
        match events.recv().await.unwrap() {
            SessionEvent::Text(text) => {
                assert_eq!(text, "working");
                break;
            }
            SessionEvent::Error(e) => panic!("{e}"),
            _ => {}
        }
    }
    let f8 = |pressed| {
        io.physical(InputKind::Key {
            key: "F8".into(),
            pressed,
        })
    };
    f8(true);
    let second = read(&mut ws).await;
    assert_eq!(*io.pointing_cue.lock().unwrap(), Some(point));
    f8(false);
    let third = read(&mut ws).await;
    assert!(io.pointing_cue.lock().unwrap().is_none());
    cancel(&mut ws, &owner, &io).await;
    assert_eq!(brain.usage().images_sent, 3);

    let [clean, marked, recovered] = [&first, &second, &third].map(decode);
    assert!(
        clean.bytes == recovered.bytes,
        "release failed to restore the clean frame"
    );
    assert!(clean.bytes != marked.bytes, "missing mark");
    let (w, h) = marked.rgb.dimensions();
    assert!(w <= edge && h * 16 == w * 9);
    let (diameter, offset, contrast) = measure(&clean.rgb, &marked.rgb);
    json!({"vision_max_edge":edge,"source":[width,height],"decoded":[w,h],
        "jpeg_bytes":marked.bytes.len(),"base64_bytes":marked.b64,
        "base64_le_262144":clean.b64.max(marked.b64).max(recovered.b64)<=262_144,
        "clean_jpeg_bytes":clean.bytes.len(),"clean_base64_bytes":clean.b64,
        "diameter_px":diameter,"centroid_offset_px":offset,"contrast_ratio":contrast,
        "sequence":["clean","marked","clean"],"stale_actuations":io.applied.lock().unwrap().len()})
}

pub async fn matrix() {
    println!(
        "\nJPEG measurement: background RGB(48,48,48), target (0.5,0.5), channel delta >= 64, mean linear luminance ratio with 0.05 offset"
    );
    for edge in [512, 768, 1024, 1280] {
        for (w, h) in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)] {
            let row = timeout(Duration::from_secs(180), sample(edge, w, h))
                .await
                .unwrap();
            println!("JPEG {row}");
        }
    }
}
