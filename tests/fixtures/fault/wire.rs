//! Real bounded Brain and Owner. Only the native desktop and peer are fixtures.
use super::{http::Request, listen};
use crate::support::{self, Harness};
use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    config::{AppConfig, EnvFileStore},
    control::{self, CommandOrigin, CommandOutcome},
    desktop::Primitive,
    frame::FrameDelivery,
    models::{Brain, BrainEvent, BrainInput, Ctx, Input, Output, routing},
};
use futures::StreamExt;
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};

// Lose only the second delivery receipt. Keep the same HTTP requests, JPEG,
// tool replies and real envelope from the adapter in both arms of the test.
struct LoseRefresh(Arc<dyn Brain>);

impl Brain for LoseRefresh {
    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let mut sent = 0;
        self.0
            .open(ctx, input)
            .filter(move |item| {
                let forward = if matches!(
                    item,
                    Ok(BrainEvent::FrameDelivery {
                        delivery: FrameDelivery::Sent(_),
                        ..
                    })
                ) {
                    sent += 1;
                    sent != 2
                } else {
                    true
                };
                std::future::ready(forward)
            })
            .boxed()
    }
}

fn tail(req: &Request) -> &Value {
    let messages = req.body["messages"].as_array().unwrap();
    let (last, history) = messages.split_last().unwrap();
    assert!(history.iter().all(|m| m.get("images").is_none()));
    last
}

fn feedback(req: &Request, name: &str) -> Value {
    // The live Owner can append user context after the named tool result.
    let tool = req.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .expect("missing tool response");
    assert_eq!(tool["tool_name"], name);
    serde_json::from_str(tool["content"].as_str().unwrap()).unwrap()
}

fn image(req: &Request) -> image::RgbImage {
    let data = tail(req)["images"][0].as_str().expect("current JPEG");
    let bytes = STANDARD.decode(data).unwrap();
    image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
        .unwrap()
        .into_rgb8()
}

async fn tool(req: Request, name: &str, args: Value) {
    let record = json!({
        "message":{"role":"assistant","tool_calls":[{"function":{"name":name,"arguments":args}}]},
        "done":true
    });
    req.reply(200, "application/x-ndjson", &format!("{record}\n"))
        .await;
}

pub async fn recovery(refresh: &str, ack: bool) {
    let listener = listen().await;
    let cfg = AppConfig::from_toml_str(&format!(
        r#"version=1
[routing]
brain="local"
speech="disabled"
decide="disabled"
[providers.local]
kind="ollama"
model="test-model"
endpoint="http://{}"
timeout_secs=5
"#,
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let io = Arc::new(Harness::default());
    let mut bundle = routing::build_models_for_app(&cfg, &EnvFileStore::new("env")).unwrap();
    if !ack {
        bundle.brain = Arc::new(LoseRefresh(bundle.brain));
    }
    let owner = control::start_control(support::config(), io.clone(), io.clone(), None, bundle)
        .await
        .unwrap();
    let prompt = owner.command_with_origin(CommandOrigin::Cli, "recover observation".into());
    let server = async {
        let request = || Request::read(&listener, "/api/chat");
        let first = request().await;
        let initial = image(&first);
        assert_eq!(initial.dimensions(), (64, 48));
        let old = owner.status().await.unwrap().observation_id.unwrap();
        io.fail_capture.store(true, Ordering::SeqCst);
        tool(
            first,
            "semantic_action",
            json!({"intent":"launch_app","target":"Notes","expected_effect":"Notes opened"}),
        )
        .await;

        let lost = request().await;
        let result = feedback(&lost, "semantic_action");
        assert_eq!(result["status"], "applied_unverified", "{result}");
        assert_eq!(result["observation_id"], old);
        assert_eq!(result["retryable"], false);
        assert!(
            result["reason"]
                .as_str()
                .unwrap()
                .contains("Capture failed")
        );
        assert!(tail(&lost).get("images").is_none());
        assert_eq!(owner.status().await.unwrap().observation_id, None);
        assert!(io.applied.lock().unwrap().is_empty());
        // Change the desktop after the failed capture. Only the Owner takes
        // the recovery sample. A replay of the first JPEG cannot pass.
        io.pixel.store(255, Ordering::SeqCst);
        io.fail_capture.store(false, Ordering::SeqCst);
        tool(
            lost,
            refresh,
            if refresh == "inspect" {
                json!({})
            } else {
                json!({"ms":1})
            },
        )
        .await;

        let renewed = request().await;
        let result = feedback(&renewed, refresh);
        assert_eq!(result["status"], "executed", "{result}");
        let current = owner.status().await.unwrap().observation_id.unwrap();
        assert_eq!(current, old + 1);
        let decoded = image(&renewed);
        assert_eq!(decoded.dimensions(), (64, 48));
        assert!(decoded.get_pixel(31, 23)[1] > initial.get_pixel(31, 23)[1] + 64);
        assert!(io.applied.lock().unwrap().is_empty());
        tool(renewed, "text", json!({"text":"only once"})).await;

        let last = request().await;
        let result = feedback(&last, "text");
        if ack {
            assert_eq!(result["status"], "executed", "{result}");
            assert_eq!(result["observation_id"], current);
            assert_eq!(
                *io.applied.lock().unwrap(),
                [(current, Primitive::Text("only once".into()))]
            );
        } else {
            assert_eq!(result["status"], "nack", "{result}");
            assert_eq!(result["reason"], "Stale observation");
            assert!(io.applied.lock().unwrap().is_empty());
        }
        last.reply(
            200,
            "application/x-ndjson",
            r#"{"message":{"role":"assistant","content":"done"},"done":true}"#,
        )
        .await;
    };
    let (outcome, ()) = tokio::join!(prompt, server);
    // Even a later refusal cannot undo the launch receipt.
    assert_eq!(outcome.unwrap(), CommandOutcome::AppliedUnverified);
    owner.stop().await.unwrap();
}
