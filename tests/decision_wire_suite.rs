#[path = "models_motor_fixtures.rs"]
pub mod fixture;
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use deskdive::{
    config::{AppConfig, EnvFileStore},
    control::{Action, Update},
    desktop::MouseButton,
    models::{
        AddressabilityVerdict, Catalog, ModelBundle, ModelError, MotorEvent, MotorGoal,
        RerankInput, RerankVerdict, RiskEscalation, RiskInput, RoutePlan, SessionMeter, Target,
        Verdict, VerifyFramesInput, decider,
    },
};
use fixture::{ctx, observation, profile};
use futures::{StreamExt, TryStreamExt, stream};
use serde_json::json;
use tokio::{io::AsyncWriteExt, net::TcpListener, time::Instant};

fn routes(
    endpoint: &str,
    provider: &str,
    extra_routes: &str,
    meter: Option<SessionMeter>,
) -> Result<ModelBundle, ModelError> {
    let app = AppConfig::from_toml_str(&format!(
        "version=1\n[providers.check]\nendpoint='{endpoint}'\napi_key_env='CARGO_PKG_NAME'\n{provider}\n[routing]\ndecide='check'\n{extra_routes}"
    ))?;
    let dir = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(dir.path().join("keys"));
    RoutePlan::resolve(&app, &Catalog::builtin())?.bind(&app, &store, meter)
}

fn pair() -> VerifyFramesInput {
    let before = observation(1).frame;
    let mut after = before.clone();
    Arc::make_mut(&mut after).put_pixel(96, 46, image::Rgba([255; 4]));
    VerifyFramesInput {
        before,
        after,
        expected_effect: "Build status changed".into(),
        stop_condition: Some("Build finished".into()),
    }
}

fn candidates() -> RerankInput {
    RerankInput {
        query: "current workspace".into(),
        candidates: vec!["First".into(), "Second".into()],
        frame: Some(observation(1).frame),
    }
}

fn click(query: &str) -> RiskInput {
    RiskInput {
        update: Update::Ready(Action::Click {
            target: Target::Query(query.into()),
            button: MouseButton::Left,
            count: 1,
        }),
        frame: None,
    }
}

#[tokio::test]
async fn opencode_jev_keeps_prefix_and_named_text_without_uploading_frames() {
    for (base, path, model) in [
        (
            "/inference/go/systemone/v1/",
            "/inference/go/systemone/v1/systemone",
            "jev-1.14",
        ),
        (
            "/inference/systemone/v1/systemone",
            "/inference/systemone/v1/systemone",
            "jev-1.13-free",
        ),
        ("/zen/v1", "/zen/v1/systemone", "jev-1.13-free"),
    ] {
        let (url,requests) = fixture::http(vec![
            json!({"model":model,"answers":{"command":{"type":"noul","noul":0.99}},
                "usage":{"input_tokens":354,"output_tokens":61,"cost":0,"opencode":{"billing_source":"go"}}}),
            json!({"model":model,"answers":{"review":{"type":"noul","noul":0.23}}}),
        ]).await;
        let d = routes(
            &format!("{url}{base}"),
            &format!("kind='opencode'\nmodel='{model}'"),
            "",
            None,
        )
        .unwrap()
        .decider;
        assert_eq!(
            d.addressability_with_context(ctx(), "that one?".into(), vec!["file menu".into()])
                .await
                .unwrap(),
            AddressabilityVerdict::Command
        );
        let risk = RiskInput {
            update: Update::Ready(Action::Text("hello".into())),
            frame: Some(observation(1).frame),
        };
        assert_eq!(
            d.risk_escalation(ctx(), risk).await.unwrap(),
            RiskEscalation::Review
        );
        assert_eq!(
            d.rerank_candidates(ctx(), candidates()).await.unwrap(),
            RerankVerdict::Uncertain
        );
        assert!(matches!(
            d.verify_frames(ctx(), pair()).await,
            Err(ModelError::Config(_))
        ));
        let captured = requests.await.unwrap();
        for request in &captured {
            assert!(request.headers.starts_with(&format!("POST {path} HTTP")));
            assert!(
                request
                    .headers
                    .to_lowercase()
                    .contains("authorization: bearer deskdive")
            );
            assert_eq!(request.body["model"], model);
            assert!(request.body.get("images").is_none());
            assert!(request.body.get("mode").is_none());
        }
        assert_eq!(
            captured[0].body["state"],
            json!({"transcript":"that one?","recent_lines":["file menu"]})
        );
        assert_eq!(captured[0].body["questions"]["command"]["type"], "noul");
        assert_eq!(captured[1].body["questions"]["review"]["type"], "noul");
    }
}

#[tokio::test]
async fn systemone_uses_ordered_images_and_typed_questions_without_guessing_candidates() {
    let (url,requests)=fixture::http(vec![
        json!({"answers":{"effect":{"type":"noul","noul":0.9},"stop":{"type":"noul","noul":0.1}}}),
        json!({"answers":{"candidate":{"type":"choice","choice":"candidate_1","confidence":1,"probabilities":{"candidate_0":0,"candidate_1":1}}}}),
        json!({"answers":{"candidate":{"type":"choice","choice":"candidate_2","confidence":1}}}),
        json!({"answers":{"candidate":{"type":"choice","choice":"candidate_1","confidence":0.5}}}),
        json!({"answers":{"candidate":{"type":"choice","choice":"candidate_1","confidence":1,"probabilities":{"candidate_0":1,"candidate_1":1}}}}),
        json!({"answers":{"candidate":{"type":"score","score":0.23,"confidence":0.54,"probabilities":{"0":0.77,"1":0.23}}}}),
        json!({"answers":{"command":{"type":"noul","noul":1.1}}}),
        json!({"answers":{"review":{"type":"noul","noul":-0.2}}}),
    ]).await;
    let d = routes(
        &url,
        "kind='seppia'\nprotocol='systemone'\nmodel='local'",
        "",
        None,
    )
    .unwrap()
    .decider;
    let result = d.verify_frames(ctx(), pair()).await.unwrap();
    assert!(
        matches!(result,Verdict::Confirmed{reason} if reason.contains("0.9") && reason.contains("0.1"))
    );
    assert_eq!(
        d.rerank_candidates(ctx(), candidates()).await.unwrap(),
        RerankVerdict::Selected { index: 1 }
    );
    for _ in 0..3 {
        assert_eq!(
            d.rerank_candidates(ctx(), candidates()).await.unwrap(),
            RerankVerdict::Uncertain
        );
    }
    let mut one = candidates();
    one.candidates.pop();
    assert_eq!(
        d.rerank_candidates(ctx(), one).await.unwrap(),
        RerankVerdict::Uncertain
    );
    assert!(matches!(
        d.addressability(ctx(), "that one?".into()).await,
        Err(ModelError::Protocol(_))
    ));
    assert_eq!(
        d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
        RiskEscalation::Review
    );
    let requests = requests.await.unwrap();
    assert!(requests[0].headers.starts_with("POST /v1/systemone HTTP"));
    let body = &requests[0].body;
    assert_eq!(body["state"]["stop_condition"], "Build finished");
    assert_eq!(body["questions"]["effect"]["type"], "noul");
    assert_eq!(body["questions"]["stop"]["type"], "noul");
    assert_eq!(body["images"].as_array().unwrap().len(), 2);
    assert_eq!(body["images"][0], requests[1].body["images"][0]);
    assert_ne!(body["images"][0], body["images"][1]);
    assert!(
        body["images"][0]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    let choice = &requests[1].body["questions"]["candidate"];
    assert_eq!(choice["type"], "choice");
    assert_eq!(
        choice["criteria"],
        json!({"candidate_0":"First","candidate_1":"Second"})
    );
    let score = &requests[5].body["questions"]["candidate"];
    assert_eq!(score["type"], "score");
    assert_eq!(score["criteria"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn rerank_tracks_same_name_targets_on_the_full_frame_and_never_guesses() {
    use deskdive::{
        control::{ControlError, ResultMsg, start_control},
        desktop::{NormPoint, Primitive, Rect},
        models::motor,
    };

    let left = json!({"label":"Save","point":[100,300],"bounds":[0,100,200,500]});
    let right = json!({"label":"Save","point":[900,700],"bounds":[800,500,1000,900]});
    let (url, groundings) = fixture::http(vec![
        json!({"space":"norm1000","candidates":[left,right]}),
        json!({"space":"norm1000","candidates":[right,left]}),
        json!({"space":"norm1000","candidates":[left,right]}),
        json!({"space":"norm1000","candidates":[right,left]}),
    ])
    .await;
    let motor = motor::build(&profile("openai-grounding", Some(url)), None).unwrap();
    let allow = json!({"answers":{"review":{"type":"noul","noul":0.0}}});
    let choice = |id: &str, confidence: f64| json!({"answers":{"candidate":{"type":"choice","choice":id,"confidence":confidence}}});
    let (url, requests) = fixture::http(vec![
        allow.clone(),
        choice("candidate_1", 1.),
        allow.clone(),
        choice("candidate_0", 1.),
        allow.clone(),
        choice("candidate_1", 0.5),
        allow,
        choice("candidate_2", 1.),
    ])
    .await;
    let mut models = routes(
        &url,
        "kind='seppia'\nprotocol='systemone'\nmodel='local'",
        "",
        None,
    )
    .unwrap();
    let io = Arc::new(support::Harness::default());
    io.observations
        .lock()
        .unwrap()
        .extend((1..=4).map(observation));
    models.motor = motor;
    models.verify = io.clone();
    let owner = start_control(support::config(), io.clone(), io.clone(), None, models)
        .await
        .unwrap();
    let query = r#"{"query":"right Save","roi":{"x":-150,"y":75,"width":101,"height":51}}"#;
    let submit = async || {
        let envelope = support::envelope(&owner.status().await.unwrap());
        owner.submit(envelope, support::query_click(query)).await
    };
    for _ in 0..2 {
        assert!(matches!(submit().await.unwrap(), ResultMsg::Verified(_)));
    }
    for _ in 0..2 {
        assert!(
            matches!(submit().await, Err(ControlError::Model(ModelError::Protocol(msg))) if msg == "Ambiguous motor target")
        );
    }
    let click = Primitive::Click {
        point: NormPoint { x: 0.7, y: 0.6 },
        button: MouseButton::Left,
        count: 1,
    };
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(1, click.clone()), (2, click)]
    );
    let bounds = Rect {
        x: -70,
        y: 100,
        width: 21,
        height: 21,
    };
    assert_eq!(
        io.checks
            .lock()
            .unwrap()
            .iter()
            .map(|check| check.target_roi)
            .collect::<Vec<_>>(),
        [Some(bounds); 2]
    );
    assert_eq!(groundings.await.unwrap().len(), 4);
    let requests = requests.await.unwrap();
    let left = ("0.3, 0.4", "x=25, y=15, w=11, h=11");
    let right = ("0.7, 0.6", "x=65, y=25, w=11, h=11");
    for (i, positions) in [(1, [left, right]), (3, [right, left])] {
        let body = &requests[i].body;
        let criteria = &body["questions"]["candidate"]["criteria"];
        for (index, (position, bounds)) in positions.into_iter().enumerate() {
            let id = format!("candidate_{index}");
            let name = &criteria[&id];
            assert_eq!(name, &body["state"]["candidates"][index]);
            let description = name.as_str().unwrap();
            for field in [id.as_str(), "Save", position, bounds] {
                assert!(description.contains(field), "{description}");
            }
        }
    }
}

#[tokio::test]
async fn openai_decisions_matches_names_across_reordered_arrays_and_rejects_duplicates() {
    let (url,requests)=fixture::http(vec![
        json!({"answers":[{"name":"command","type":"predicate","probability":0.5}]}),
        json!({"answers":[{"name":"review","type":"predicate","probability":0.2}]}),
        json!({"answers":[{"name":"stop","type":"predicate","probability":0.99},{"name":"effect","type":"predicate","probability":0.05}]}),
        json!({"answers":[{"name":"candidate","type":"choice","choice":"candidate_0","confidence":0.91,
            "probabilities":[{"value":"candidate_1","probability":0.09},{"value":"candidate_0","probability":0.91}]}]}),
        json!({"answers":[{"name":"candidate","type":"score","score":0.92}]}),
        json!({"answers":[{"name":"review","type":"predicate","probability":1},{"name":"review","type":"predicate","probability":0}]}),
        json!({"answers":[{"name":"review","type":"refusal"}]}),
    ]).await;
    let d = routes(
        &format!("{url}/proxy/v1/decisions/"),
        "kind='openai-decisions'\nmodel='gpt-6-luna'",
        "",
        None,
    )
    .unwrap()
    .decider;
    assert_eq!(
        d.addressability(ctx(), "that one?".into()).await.unwrap(),
        AddressabilityVerdict::Uncertain
    );
    assert_eq!(
        d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
        RiskEscalation::Allow
    );
    assert!(matches!(
        d.verify_frames(ctx(), pair()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert_eq!(
        d.rerank_candidates(ctx(), candidates()).await.unwrap(),
        RerankVerdict::Selected { index: 0 }
    );
    let mut one = candidates();
    one.candidates.pop();
    assert_eq!(
        d.rerank_candidates(ctx(), one).await.unwrap(),
        RerankVerdict::Selected { index: 0 }
    );
    for _ in 0..2 {
        assert_eq!(
            d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
            RiskEscalation::Review
        );
    }
    let requests = requests.await.unwrap();
    assert!(
        requests[0]
            .headers
            .starts_with("POST /proxy/v1/decisions HTTP")
    );
    assert_eq!(requests[0].body["questions"][0]["type"], "predicate");
    assert_eq!(requests[1].body["questions"][0]["name"], "review");
    let body = &requests[2].body;
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(body["questions"][0]["name"], "effect");
    assert_eq!(body["questions"][1]["name"], "stop");
    let content = &body["input"][0]["content"];
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(content[2]["type"], "input_image");
    assert_ne!(content[1]["image_url"], content[2]["image_url"]);
    assert_eq!(
        requests[3].body["questions"][0]["choices"][1],
        json!({"value":"candidate_1","description":"Second"})
    );
    assert_eq!(
        requests[4].body["questions"][0]["levels"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn implicit_systemone_keeps_both_legacy_endpoints() {
    for kind in ["vlx", "os_then_vlx", "systemone"] {
        let (url,requests)=fixture::http(vec![
            json!({"verdict":"allow","reason":"Only navigating"}),
            json!({"answers":{"effect":{"type":"noul","noul":0.8},"stop":{"type":"noul","noul":0.1}},"usage":{"latency_ms":2}})
        ]).await;
        let d = routes(
            &format!("{url}/v1/systemone"),
            &format!("kind='{kind}'"),
            "",
            None,
        )
        .unwrap()
        .decider;
        assert_eq!(
            d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
            RiskEscalation::Allow
        );
        assert!(matches!(
            d.verify_frames(ctx(), pair()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        let requests = requests.await.unwrap();
        assert!(requests[0].headers.starts_with("POST /v1/decider HTTP"));
        assert_eq!(requests[0].body["mode"], "risk_escalation");
        assert!(requests[1].headers.starts_with("POST /v1/systemone HTTP"));
        assert_eq!(
            requests[1].body["questions"]["effect"]["noul"],
            "Build status changed"
        );
        assert!(requests[1].body.get("images").is_none());
    }
}

#[tokio::test]
async fn generative_routes_accept_rationales_and_use_their_own_image_and_auth_format() {
    let verdict = r#"{"verdict":"allow","reason":"Only navigating"}"#;
    let chat = json!({"choices":[{"message":{"content":verdict}}]});
    for (kind, base, path, reply) in [
        ("sglang-omni", "/v1", "/v1/chat/completions", chat.clone()),
        ("deepseek-chat", "", "/chat/completions", chat),
        (
            "ollama",
            "/api/",
            "/api/chat",
            json!({"message":{"content":verdict}}),
        ),
        (
            "anthropic",
            "/v1",
            "/v1/messages",
            json!({"content":[{"type":"text","text":verdict}]}),
        ),
        (
            "openai-responses",
            "/v1",
            "/v1/responses",
            json!({"status":"completed","output":[
            {"type":"reasoning"},{"type":"message","content":[{"type":"output_text","text":verdict}]}]}),
        ),
        (
            "gemini-http",
            "/v1beta",
            "/v1beta/models/local:generateContent",
            json!({"candidates":[{"content":{"parts":[{"thought":true,"text":"reasoning"},{"text":verdict}]}}]}),
        ),
    ] {
        let (url, requests) = fixture::http(vec![reply]).await;
        let models = routes(
            &format!("{url}{base}"),
            &format!("kind='{kind}'\nmodel='local'"),
            "",
            None,
        )
        .unwrap();
        let risk = RiskInput {
            frame: Some(pair().after),
            ..click("Downloads")
        };
        assert_eq!(
            models.decider.risk_escalation(ctx(), risk).await.unwrap(),
            RiskEscalation::Allow,
            "{kind}"
        );
        let request = &requests.await.unwrap()[0];
        assert!(
            request.headers.starts_with(&format!("POST {path} HTTP")),
            "{kind}"
        );
        let headers = request.headers.to_lowercase();
        let auth = match kind {
            "anthropic" => "x-api-key: deskdive",
            "gemini-http" => "x-goog-api-key: deskdive",
            _ => "authorization: bearer deskdive",
        };
        assert!(headers.contains(auth));
        let body = &request.body;
        let image = match kind {
            "anthropic" => {
                assert!(headers.contains("anthropic-version: 2023-06-01"));
                &body["messages"][0]["content"][1]["source"]["data"]
            }
            "gemini-http" => &body["contents"][0]["parts"][1]["inlineData"]["data"],
            "openai-responses" => &body["input"][0]["content"][1]["image_url"],
            "ollama" => &body["messages"][0]["images"][0],
            _ => {
                if kind == "deepseek-chat" {
                    assert_eq!(body["thinking"]["type"], "disabled");
                    assert!(body.get("chat_template_kwargs").is_none());
                } else {
                    assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
                }
                &body["messages"][0]["content"][1]["image_url"]["url"]
            }
        };
        let prefix = if matches!(kind, "gemini-http" | "anthropic" | "ollama") {
            "iVBOR"
        } else {
            "data:image/png;base64,iVBOR"
        };
        assert!(image.as_str().unwrap().starts_with(prefix), "{kind}");
    }
}

#[tokio::test]
async fn decision_and_grounding_share_the_cap_and_chat_settings() {
    let (url,requests)=fixture::http(vec![
        json!({"choices":[{"message":{"content":"{\"verdict\":\"ignore\"}"}}],"usage":{"prompt_tokens":2}}),
        json!({"choices":[{"message":{"content":"{\"point\":[0.3,0.5]}"}}],"usage":{"prompt_tokens":2}}),
    ]).await;
    let meter = SessionMeter::new(Some(10));
    let bundle = routes(
        &url,
        "kind='openai-compat'\nmodel='gpt-4o'\nthinking=false\ncache={ id_slot=3 }",
        "motor='check'",
        Some(meter.clone()),
    )
    .unwrap();
    assert_eq!(
        bundle
            .decider
            .addressability(ctx(), "that one?".into())
            .await
            .unwrap(),
        AddressabilityVerdict::Ignore
    );
    assert_eq!(meter.known_micro_usd(), 5);
    let mut run = bundle.motor.run(
        ctx(),
        MotorGoal::Locate {
            query: Target::Query("Downloads".into()),
        },
        stream::iter([observation(1)]).boxed(),
    );
    assert!(matches!(
        run.try_next().await.unwrap(),
        Some(MotorEvent::Target { .. })
    ));
    assert_eq!(meter.known_micro_usd(), 10);
    assert!(
        matches!(bundle.decider.addressability(ctx(),"that one?".into()).await,Err(ModelError::Unavailable(reason)) if reason.contains("spending limit"))
    );
    for request in requests.await.unwrap() {
        assert_eq!(request.body["model"], "gpt-4o");
        assert_eq!(
            request.body["chat_template_kwargs"]["enable_thinking"],
            false
        );
        assert_eq!(request.body["id_slot"], 3);
        assert_eq!(request.body["cache_prompt"], true);
    }
}

#[tokio::test]
async fn remote_risk_failures_require_review_and_preserve_cancellation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut profile = profile(
        "openai-compat",
        Some(format!("http://{}", listener.local_addr().unwrap())),
    );
    profile.thinking = Some(true);
    let d = decider::composite::build(&profile, None, vec![]).unwrap();
    let server = tokio::spawn(async move {
        for (status, body) in [
            ("503 Unavailable", ""),
            ("401 Unauthorized", ""),
            ("200 OK", "{\"verdict\":\"unknown\"}"),
            ("200 OK", ""),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = fixture::request(&mut socket).await;
            assert!(request.body.get("chat_template_kwargs").is_none());
            assert!(!request.body.to_string().contains("Delete"));
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    assert_eq!(
        d.risk_escalation(ctx(), click("Delete account"))
            .await
            .unwrap(),
        RiskEscalation::Review
    );
    let cancelled = ctx();
    cancelled.cancellation_token.cancel();
    assert!(matches!(
        d.risk_escalation(cancelled, click("Downloads")).await,
        Err(ModelError::Cancelled)
    ));
    let mut expired = ctx();
    expired.deadline = Instant::now() - Duration::from_millis(1);
    assert!(matches!(
        d.risk_escalation(expired, click("Downloads")).await,
        Err(ModelError::DeadlineExceeded)
    ));
    for _ in 0..4 {
        assert_eq!(
            d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
            RiskEscalation::Review
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn incomplete_or_rejected_decisions_never_allow_but_still_settle_reported_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let meter = SessionMeter::new(Some(10));
    let d = routes(
        &url,
        "kind='openai-compat'\nmodel='gpt-4o'",
        "",
        Some(meter.clone()),
    )
    .unwrap()
    .decider;
    let server = tokio::spawn(async move {
        for status in ["200 OK", "400 Bad Request"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            fixture::request(&mut socket).await;
            let body = json!({
                "choices":[{"finish_reason":"length","message":{"content":{"verdict":"allow"}}}],
                "usage":{"prompt_tokens":2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    for spent in [5, 10] {
        assert_eq!(
            d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
            RiskEscalation::Review
        );
        assert_eq!(meter.known_micro_usd(), spent);
    }
    server.await.unwrap();
}

#[test]
fn generic_decisions_require_a_model_and_visual_routes_reject_text_only_jev() {
    let url = "http://127.0.0.1:1/v1";
    for config in ["kind='opencode'", "kind='openai-decisions'"] {
        assert!(
            matches!(routes(url,config,"",None),Err(ModelError::Config(reason)) if reason.contains("model"))
        );
    }
    assert!(matches!(
        routes(
            url,
            "kind='opencode'\nmodel='jev-1.14'",
            "verify='check'",
            None
        ),
        Err(ModelError::Config(_))
    ));
}

fn condition() -> deskdive::models::ConditionInput {
    deskdive::models::ConditionInput {
        frame: observation(1).frame,
        condition: "Is the download complete?".into(),
    }
}

#[tokio::test]
async fn semantic_conditions_use_visual_predicates_or_report_uncertainty() {
    use deskdive::models::{ConditionVerdict as V, Decider, LocalDecider};
    assert!(matches!(
        LocalDecider::default()
            .assess_condition(ctx(), condition())
            .await,
        Ok(V::Uncertain { .. })
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let text = routes(&url, "kind='opencode'\nmodel='jev-1.14'", "", None)
        .unwrap()
        .decider;
    assert!(matches!(
        text.assess_condition(ctx(), condition()).await,
        Ok(V::Uncertain { .. })
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(25), listener.accept())
            .await
            .is_err()
    );

    for (config, name, answer) in [
        (
            "kind='seppia'\nprotocol='systemone'\nmodel='local'",
            "condition",
            json!({"answers":{"condition":{"type":"noul","noul":0.8}}}),
        ),
        (
            "kind='openai-decisions'\nmodel='gpt-6-luna'",
            "condition",
            json!({"answers":[{"name":"condition","type":"predicate","probability":0.95}]}),
        ),
        (
            "kind='vlx'",
            "stop",
            json!({"answers":{"effect":{"type":"noul","noul":0.1},"stop":{"type":"noul","noul":0.9}}}),
        ),
    ] {
        let (url, requests) = fixture::http(vec![answer, json!({"answers":{}})]).await;
        let d = routes(&url, config, "", None).unwrap().decider;
        assert!(
            matches!(
                d.assess_condition(ctx(), condition()).await,
                Ok(V::Match { .. })
            ),
            "{config}"
        );
        assert!(matches!(
            d.assess_condition(ctx(), condition()).await,
            Ok(V::Uncertain { .. })
        ));
        let body = &requests.await.unwrap()[0].body;
        assert!(body.to_string().contains(&condition().condition));
        assert!(body.to_string().contains("data:image/png;base64,"));
        if name == "stop" {
            assert_eq!(body["before"], body["after"]);
            assert_eq!(body["questions"]["stop"]["noul"], condition().condition);
        } else if body["questions"].is_array() {
            assert_eq!(body["questions"][0]["name"], name);
            assert_eq!(body["input"][0]["content"].as_array().unwrap().len(), 2);
        } else {
            assert_eq!(body["questions"][name]["type"], "noul");
            assert_eq!(body["images"].as_array().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn generative_conditions_send_one_frame_in_each_native_format() {
    use deskdive::models::ConditionVerdict;
    let text = r#"{"verdict":"no_match","reason":"Still downloading"}"#;
    for (kind, reply) in [
        (
            "openai-compat",
            json!({"choices":[{"message":{"content":text}}]}),
        ),
        ("ollama", json!({"message":{"content":text}})),
        (
            "anthropic",
            json!({"content":[{"type":"text","text":text}]}),
        ),
        (
            "openai-responses",
            json!({"status":"completed","output_text":text}),
        ),
        (
            "gemini-http",
            json!({"candidates":[{"content":{"parts":[{"text":text}]}}]}),
        ),
    ] {
        let (url, requests) = fixture::http(vec![reply]).await;
        let d = routes(&url, &format!("kind='{kind}'\nmodel='local'"), "", None)
            .unwrap()
            .decider;
        assert!(
            matches!(
                d.assess_condition(ctx(), condition()).await,
                Ok(ConditionVerdict::NoMatch { .. })
            ),
            "{kind}"
        );
        let body = requests.await.unwrap()[0].body.to_string();
        assert_eq!(body.matches("iVBOR").count(), 1);
        assert!(body.contains(&condition().condition));
    }
}

#[tokio::test]
async fn standard_shortcuts_need_valid_movement_or_positive_editable_focus() {
    use deskdive::{control::ExecutionMode, desktop::NormPoint};
    let (url, requests) = fixture::http(vec![json!({"verdict":"review"}); 3]).await;
    let d = routes(&url, "kind='openai-compat'\nmodel='local'", "", None)
        .unwrap()
        .decider;
    let point = Target::Point(NormPoint { x: 0.25, y: 0.5 });
    let risk = |action| RiskInput {
        update: Update::Ready(action),
        frame: None,
    };
    let movement = risk(Action::Move {
        target: point.clone(),
    });
    let scroll = |delta| {
        risk(Action::Scroll {
            target: point.clone(),
            delta,
        })
    };
    for input in [movement.clone(), scroll(-3)] {
        assert_eq!(
            d.risk_escalation(ctx(), input).await.unwrap(),
            RiskEscalation::Allow
        );
    }
    assert_eq!(
        d.risk_escalation(ctx(), scroll(21)).await.unwrap(),
        RiskEscalation::Review
    );
    let text = |s: &str| risk(Action::Text(s.into()));
    assert_eq!(
        d.risk_escalation_with_focus(ctx(), text("hello"), Some(true))
            .await
            .unwrap(),
        RiskEscalation::Allow
    );
    assert_eq!(
        d.risk_escalation_with_focus(ctx(), text("delete"), Some(true))
            .await
            .unwrap(),
        RiskEscalation::Review
    );
    for editable in [None, Some(false)] {
        assert_eq!(
            d.risk_escalation_with_focus(ctx(), text("hello"), editable)
                .await
                .unwrap(),
            RiskEscalation::Review
        );
    }
    let strict = deskdive::models::Ctx {
        execution_mode: ExecutionMode::StepConfirm,
        ..ctx()
    };
    assert_eq!(
        d.risk_escalation(strict, movement).await.unwrap(),
        RiskEscalation::Review
    );
    assert_eq!(requests.await.unwrap().len(), 3);
}

#[tokio::test]
async fn standard_text_admission_skips_a_stalled_check_only_with_fresh_editable_focus() {
    use deskdive::{
        control::{Envelope, ResultMsg, SessionState, start_control},
        desktop::{FakeDesktop, Primitive, WindowInfo},
        overlay::FakeOverlay,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let models = routes(&url, "kind='openai-compat'\nmodel='local'", "", None).unwrap();
    let window = |editable| WindowInfo {
        id: "editor".into(),
        title: "Draft".into(),
        app: None,
        editable,
        bounds: None,
    };
    for editable in [Some(true), None, Some(false)] {
        let desktop = Arc::new(FakeDesktop::new());
        let control = start_control(
            Default::default(),
            desktop.clone(),
            Arc::new(FakeOverlay::default()),
            None,
            models.clone(),
        )
        .await
        .unwrap();
        desktop.set_active_window(Some(window(Some(true))));
        let frame = control.observe(Default::default()).await.unwrap();
        desktop.set_active_window(Some(window(editable)));
        let status = control.status().await.unwrap();
        let header = Envelope {
            session_id: status.session_id,
            generation_id: status.generation_id,
            scene_revision: status.scene_revision,
            observation_id: Some(frame.observation_id),
            seq: status.next_seq,
            command_id: "literal".into(),
        };
        let submit = control.submit(header, Update::Ready(Action::Text("hello".into())));
        if editable == Some(true) {
            let result = tokio::select! {
                result = submit => result.unwrap(),
                _ = listener.accept() => panic!("editable literal reached the secondary Decider"),
                _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("editable literal exceeded the secondary check budget"),
            };
            assert!(matches!(result, ResultMsg::Executed { .. }));
            assert_eq!(desktop.recorded(), [Primitive::Text("hello".into())]);
        } else {
            let (result, _stalled) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(submit, listener.accept())
            })
            .await
            .unwrap();
            assert!(matches!(result.unwrap(), ResultMsg::Nack { .. }));
            assert_eq!(
                control.status().await.unwrap().state,
                SessionState::Reviewing
            );
            assert!(desktop.recorded().is_empty());
        }
        control.stop().await.unwrap();
    }
}

#[tokio::test]
async fn stalled_secondary_check_returns_review_and_stalled_condition_is_uncertain() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let d = routes(
        &url,
        "kind='openai-compat'\nmodel='local'\ntimeout_secs=1",
        "",
        None,
    )
    .unwrap()
    .decider;
    let risk = tokio::time::timeout(
        Duration::from_secs(1),
        d.risk_escalation(ctx(), click("Downloads")),
    )
    .await
    .unwrap();
    assert_eq!(risk.unwrap(), RiskEscalation::Review);
    let verdict = tokio::time::timeout(
        Duration::from_secs(2),
        d.assess_condition(ctx(), condition()),
    )
    .await
    .unwrap();
    assert!(matches!(
        verdict,
        Ok(deskdive::models::ConditionVerdict::Uncertain { .. })
    ));
}

#[tokio::test]
async fn m1_singleton_candidates_use_typed_score_and_resolved_target_skips_rerank() {
    use deskdive::{
        control::{ControlError, ResultMsg, start_control},
        desktop::NormPoint,
        models::GroundingCandidate,
    };
    let allow = json!({"answers":{"review":{"type":"noul","noul":0.0}}});
    let (url, requests) = fixture::http(vec![
        allow.clone(),
        json!({"answers":{"candidate":{"type":"score","score":0.23}}}),
        allow,
    ])
    .await;
    let mut models = routes(
        &url,
        "kind='seppia'\nprotocol='systemone'\nmodel='local'",
        "",
        None,
    )
    .unwrap();
    let io = Arc::new(support::Harness::default());
    models.motor = io.clone();
    models.verify = io.clone();
    let c = start_control(support::config(), io.clone(), io.clone(), None, models)
        .await
        .unwrap();
    let submit = async || {
        c.submit(
            support::envelope(&c.status().await.unwrap()),
            support::query_click("right Save"),
        )
        .await
    };
    let point = NormPoint { x: 0.4, y: 0.8 };
    *io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Candidates {
        observation_id: 1,
        candidates: vec![GroundingCandidate {
            label: "Save".into(),
            point,
            bounds: None,
        }],
    }]);
    assert!(
        matches!(submit().await,Err(ControlError::Model(ModelError::Protocol(msg))) if msg=="Ambiguous motor target")
    );
    assert!(io.applied.lock().unwrap().is_empty());
    *io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Target {
        observation_id: 1,
        point,
        bounds: None,
    }]);
    assert!(matches!(submit().await.unwrap(), ResultMsg::Verified(_)));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    let requests = requests.await.unwrap();
    assert_eq!(requests[1].body["questions"]["candidate"]["type"], "score");
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.body["questions"].get("candidate").is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn singleton_candidate_requires_valid_score_even_when_it_is_the_only_option() {
    use deskdive::{
        control::{ControlError, ResultMsg, start_control},
        desktop::{NormPoint, Primitive},
        models::GroundingCandidate,
    };
    for (answer, selected) in [
        (
            json!({"type":"choice","choice":"candidate_1","confidence":1}),
            false,
        ),
        (json!({"type":"score","score":1.1}), false),
        (json!({"type":"score","score":1.0}), true),
    ] {
        let (url, requests) = fixture::http(vec![
            json!({"answers":{"review":{"type":"noul","noul":0.0}}}),
            json!({"answers":{"candidate":answer}}),
        ])
        .await;
        let mut models = routes(
            &url,
            "kind='seppia'\nprotocol='systemone'\nmodel='local'",
            "",
            None,
        )
        .unwrap();
        let io = Arc::new(support::Harness::default());
        models.motor = io.clone();
        models.verify = io.clone();
        let c = start_control(support::config(), io.clone(), io.clone(), None, models)
            .await
            .unwrap();
        let point = NormPoint { x: 0.4, y: 0.8 };
        *io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Candidates {
            observation_id: 1,
            candidates: vec![GroundingCandidate {
                label: "Save".into(),
                point,
                bounds: None,
            }],
        }]);
        let result = c
            .submit(
                support::envelope(&c.status().await.unwrap()),
                support::query_click("right Save"),
            )
            .await;
        if selected {
            assert!(matches!(result.unwrap(), ResultMsg::Verified(_)));
            assert_eq!(
                *io.applied.lock().unwrap(),
                [(
                    1,
                    Primitive::Click {
                        point,
                        button: MouseButton::Left,
                        count: 1,
                    }
                )]
            );
        } else {
            assert!(
                matches!(result, Err(ControlError::Model(ModelError::Protocol(msg))) if msg == "Ambiguous motor target")
            );
            assert!(io.applied.lock().unwrap().is_empty());
            assert!(io.checks.lock().unwrap().is_empty());
        }
        let requests = tokio::time::timeout(Duration::from_secs(2), requests)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requests.len(), 2);
        let body = &requests[1].body;
        assert_eq!(body["questions"]["candidate"]["type"], "score");
        assert_eq!(body["state"]["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(body["images"].as_array().unwrap().len(), 1);
        c.stop().await.unwrap();
    }
}

#[tokio::test]
async fn singleton_candidate_score_timeout_never_dispatches() {
    use deskdive::{
        control::{ControlError, start_control},
        desktop::NormPoint,
        models::GroundingCandidate,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut models = routes(
        &format!("http://{}", listener.local_addr().unwrap()),
        "kind='seppia'\nprotocol='systemone'\nmodel='local'\ntimeout_secs=1",
        "",
        None,
    )
    .unwrap();
    let io = Arc::new(support::Harness::default());
    models.motor = io.clone();
    models.verify = io.clone();
    let c = start_control(support::config(), io.clone(), io.clone(), None, models)
        .await
        .unwrap();
    *io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Candidates {
        observation_id: 1,
        candidates: vec![GroundingCandidate {
            label: "Save".into(),
            point: NormPoint { x: 0.4, y: 0.8 },
            bounds: None,
        }],
    }]);
    let server = tokio::spawn(async move {
        let (mut review, _) = listener.accept().await.unwrap();
        let request = fixture::request(&mut review).await;
        assert_eq!(request.body["questions"]["review"]["type"], "noul");
        let body = json!({"answers":{"review":{"type":"noul","noul":0.0}}}).to_string();
        review.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        drop(review);
        let (mut stalled, _) = listener.accept().await.unwrap();
        let request = fixture::request(&mut stalled).await;
        assert_eq!(request.body["questions"]["candidate"]["type"], "score");
        stalled
    });
    let envelope = support::envelope(&c.status().await.unwrap());
    let (result, stalled) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            c.submit(envelope, support::query_click("right Save")),
            server
        )
    })
    .await
    .unwrap();
    // The accepted socket remains open through the provider deadline.
    let _stalled = stalled.unwrap();
    assert!(
        matches!(
            result,
            Err(ControlError::Model(ModelError::DeadlineExceeded))
        ),
        "{result:?}"
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());
    c.stop().await.unwrap();
}
