#[path = "fixtures/surface/semantic.rs"]
pub mod semantic_fixture;
#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use deskdive::{
    config::AppConfig,
    control::{ControlHandle, ExecutionMode, GrantOwner, SessionState},
    daemon::{DaemonServer, LocalIpcClient, spawn_ipc_server},
    desktop::{FakeDesktop, InputKind, MonitorInfo, ObservationViewport, Primitive, Rect},
    host::{Host, HostCapabilities, IpcHost, LocalHost},
    mcp::{Dispatcher, serve_rw, serve_rw_attached, serve_rw_over_ipc},
    overlay::{FakeOverlay, NoopOverlay, PillState},
    telemetry::JsonlLedger,
    ui_copy::{ERR_MCP_BLOCKED, ERR_REVIEW_UNAVAILABLE},
};
use serde_json::{Value, json};
use support::*;

async fn exchange(control: &ControlHandle, requests: &[Value]) -> Vec<Value> {
    frames(control, &request_lines(requests)).await
}

fn request_lines(requests: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for request in requests {
        serde_json::to_writer(&mut bytes, request).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

async fn frames(control: &ControlHandle, bytes: &[u8]) -> Vec<Value> {
    let mut output = Vec::new();
    serve_rw(control.clone(), bytes, &mut output).await.unwrap();
    parse_frames(&output)
}

fn ipc_peer(control: &ControlHandle, dir: &std::path::Path) -> (DaemonServer, Arc<LocalIpcClient>) {
    let server = DaemonServer::new(
        control.clone(),
        Arc::new(FakeOverlay::new()),
        dir.join("app.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.join("logs")).unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    let endpoint = dir.join("run/mcp.sock");
    #[cfg(windows)]
    let endpoint =
        std::path::PathBuf::from(format!(r"\\.\pipe\deskdive-test-{}", uuid::Uuid::new_v4()));
    (server, Arc::new(LocalIpcClient::new(endpoint)))
}

async fn ipc_exchange(client: Arc<LocalIpcClient>, requests: &[Value]) -> Vec<Value> {
    let mut output = Vec::new();
    serve_rw_over_ipc(client, request_lines(requests).as_slice(), &mut output)
        .await
        .unwrap();
    parse_frames(&output)
}

async fn exchange_on(control: &ControlHandle, remote: bool, requests: &[Value]) -> Vec<Value> {
    if !remote {
        return exchange(control, requests).await;
    }
    let dir = tempfile::tempdir().unwrap();
    let (server, client) = ipc_peer(control, dir.path());
    let task = spawn_ipc_server(client.endpoint(), server.clone()).unwrap();
    let replies = ipc_exchange(client, requests).await;
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
    replies
}

fn parse_frames(output: &[u8]) -> Vec<Value> {
    assert!(output.is_empty() || output.ends_with(b"\n"));
    std::str::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| {
            let frame: Value =
                serde_json::from_str(line).expect("stdout must contain only JSON-RPC");
            assert_eq!(frame["jsonrpc"], "2.0");
            assert!(frame.get("id").is_some());
            assert_ne!(frame.get("result").is_some(), frame.get("error").is_some());
            frame
        })
        .collect()
}

#[tokio::test]
async fn handshake_and_tool_discovery_are_one_frame_per_request_and_silent_for_notifications() {
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let replies = exchange_on(&control, remote, &[
        json!({"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"local","version":"1"},"capabilities":{}},"id":"hello"}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","method":"tools/list","id":42}),
        call(43, "session_status", json!({})),
        ]).await;
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["id"], "hello");
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
        assert!(replies[0]["result"]["capabilities"]["tools"].is_object());
        assert_eq!(replies[1]["id"], 42);
        let tools = &replies[1]["result"]["tools"];
        let declarations = tools.to_string();
        for name in ["save_screenshot", "still_export"] {
            assert!(!declarations.contains(name), "MCP advertised {name}");
        }
        let tools = tools.as_array().unwrap();
        assert_eq!(tools.len(), 6);
        for name in [
            "desktop_observe",
            "desktop_act",
            "overlay_annotate",
            "session_status",
            "session_resume",
            "session_stop",
        ] {
            let tool = tools.iter().find(|item| item["name"] == name).unwrap();
            assert_eq!(tool["inputSchema"]["type"], "object");
            let properties = &tool["inputSchema"]["properties"];
            if name == "desktop_act" {
                assert_eq!(
                    properties["post_action"]["enum"],
                    json!(["automatic", "client_managed"])
                );
                assert_eq!(properties["post_action"]["default"], "automatic");
                assert_eq!(properties["return_observation"]["default"], false);
                assert_eq!(properties["request_id"]["type"], "string");
                assert!(properties["coordinates"].is_object());
                for action in [
                    "text",
                    "key",
                    "click",
                    "move",
                    "drag",
                    "scroll",
                    "inspect",
                    "wait",
                    "circle",
                    "box",
                    "arrow",
                    "label",
                    "begin_turn",
                    "finish",
                    "hold",
                    "release",
                ] {
                    assert!(
                        properties["action"]["properties"][action].is_object(),
                        "missing action {action}"
                    );
                }
            } else {
                assert!(properties.get("post_action").is_none());
                assert!(properties.get("return_observation").is_none());
            }
            match name {
                "desktop_observe" => {
                    assert_eq!(properties["include_image"]["type"], "boolean");
                    assert_eq!(properties["include_image"]["default"], true);
                    assert!(properties["source"].is_object());
                    for selector in ["monitor_id", "roi", "max_size", "since_observation_id"] {
                        assert!(properties[selector].is_object());
                    }
                }
                "session_status" => {
                    assert_eq!(properties["get_result"]["type"], "string");
                    assert_eq!(properties["take_command"]["type"], "boolean");
                    assert_eq!(properties["request_id"]["type"], "string");
                }
                "overlay_annotate" => {
                    assert_eq!(properties["request_id"]["type"], "string");
                    assert!(
                        properties["shapes"]["items"]["properties"]["normalized_rect"].is_object()
                    );
                }
                _ => {}
            }
        }
        assert_eq!(replies[2]["id"], 43);
        let status = &replies[2]["result"]["structuredContent"];
        let wire = &status["host_capabilities"];
        assert!(wire["operations"]["semantic_only"].is_boolean());
        let caps: HostCapabilities = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(caps.surface.kind, deskdive::surface::SurfaceKind::Native);
        assert!(caps.operations.observe && caps.operations.annotate && caps.operations.get_result);
        assert!(caps.action_admission);
        assert_eq!(caps.surface.max_hold_ms, 0);
        assert!(status["grant_owner"].is_null());
        assert_eq!(io.captures.load(Ordering::Relaxed), 0);
    }
}

fn call(id: i64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})
}

#[tokio::test]
async fn status_refreshes_admission_without_replacing_the_registered_client() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let host = LocalHost::new(control.clone());
    let dispatcher = Dispatcher::new(&host);
    let status = || dispatcher.dispatch(call(1, "session_status", json!({})));
    let first = status().await.unwrap();
    let caps = &first["result"]["structuredContent"]["host_capabilities"];
    assert_eq!(caps["action_admission"], true);
    for mode in [ExecutionMode::Guide, ExecutionMode::Standard] {
        control.set_execution_mode(mode).await.unwrap();
        let refreshed = status().await.unwrap();
        let current = &refreshed["result"]["structuredContent"]["host_capabilities"];
        assert_eq!(current["client_scope"], caps["client_scope"]);
        assert_eq!(current["action_admission"], mode == ExecutionMode::Standard);
    }
    dispatcher.retire().await;
}

#[tokio::test(start_paused = true)]
async fn failed_reads_keep_the_registered_client_and_its_turn_results() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let provider = Arc::new(semantic_fixture::Provider::default());
    provider.snapshot_mode.store(1, Ordering::Relaxed);
    let host = LocalHost::new(control.clone()).with_semantic_provider(provider);
    let dispatcher = Dispatcher::new(&host);
    let status = || dispatcher.dispatch(call(1, "session_status", json!({})));
    let first = status().await.unwrap();
    let client = &first["result"]["structuredContent"]["host_capabilities"]["client_scope"];
    let begin = dispatcher
        .dispatch(call(
            2,
            "desktop_act",
            json!({"request_id":"1","action":{"begin_turn":{}}}),
        ))
        .await
        .unwrap();
    assert!(begin["result"]["structuredContent"]["state"]["begun"].is_object());
    for args in [
        json!({"monitor_id":"missing"}),
        json!({"source":{"surface_id":"1","observation_id":"1"},
            "roi":{"x":0,"y":10,"width":40,"height":20}}),
        json!({"include_image":false}),
    ] {
        // Owner authorizes the read before capture, source lookup or traversal fails.
        tokio::time::advance(Duration::from_secs(10 * 60)).await;
        let failed = dispatcher
            .dispatch(call(3, "desktop_observe", args))
            .await
            .unwrap();
        assert!(failed["error"].is_object(), "{failed}");
        tokio::time::advance(Duration::from_secs(6 * 60)).await;
        let current = status().await.unwrap();
        let data = &current["result"]["structuredContent"];
        assert_eq!(data["supervision"]["external_working"], true);
        assert_eq!(&data["host_capabilities"]["client_scope"], client);
        let lookup = dispatcher
            .dispatch(call(4, "session_status", json!({"get_result":"1"})))
            .await
            .unwrap();
        assert_eq!(lookup["result"], begin["result"]);
    }
    dispatcher.retire().await;
    control.stop().await.unwrap();
}

#[tokio::test]
async fn paused_registration_recovers_semantic_reads_and_source_crops_after_resume() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let provider = Arc::new(semantic_fixture::Provider::default());
    provider.snapshot_mode.store(2, Ordering::Relaxed);
    let host = LocalHost::new(control.clone()).with_semantic_provider(provider);
    let dispatcher = Dispatcher::new(&host);
    let status = || dispatcher.dispatch(call(1, "session_status", json!({})));
    let observe = |args| dispatcher.dispatch(call(2, "desktop_observe", args));
    control.pause().await.unwrap();
    let paused = status().await.unwrap();
    let caps = &paused["result"]["structuredContent"]["host_capabilities"];
    assert_eq!(caps["operations"]["semantic_only"], false);
    assert_eq!(caps["operations"]["crop"], false);
    assert_blocked(
        &observe(json!({"include_image":false})).await.unwrap(),
        "paused",
    );

    control.resume().await.unwrap();
    let snapshot = observe(json!({"include_image":false})).await.unwrap();
    assert!(
        snapshot["result"]["structuredContent"]["semantic"].is_object(),
        "{snapshot}"
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
    let image = observe(json!({})).await.unwrap();
    let meta: Value =
        serde_json::from_str(image["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let crop = observe(json!({
        "source":meta["viewport"]["source"], "roi":{"x":0,"y":10,"width":40,"height":20}
    }))
    .await
    .unwrap();
    assert_eq!(
        crop["result"]["content"][1]["mimeType"], "image/jpeg",
        "{crop}"
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 1);
    let resumed = status().await.unwrap();
    let current = &resumed["result"]["structuredContent"]["host_capabilities"];
    assert_eq!(current["client_scope"], caps["client_scope"]);
    assert_eq!(current["operations"]["semantic_only"], true);
    assert_eq!(current["operations"]["crop"], true);
    dispatcher.retire().await;
    control.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn blocked_reads_do_not_extend_an_idle_registration() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let host = LocalHost::new(control.clone());
    let dispatcher = Dispatcher::new(&host);
    let status = || dispatcher.dispatch(call(1, "session_status", json!({})));
    let first = status().await.unwrap();
    control.pause().await.unwrap();
    tokio::time::advance(Duration::from_secs(10 * 60)).await;
    let denied = dispatcher
        .dispatch(call(2, "desktop_observe", json!({})))
        .await
        .unwrap();
    assert_blocked(&denied, "paused");
    control.resume().await.unwrap();
    tokio::time::advance(Duration::from_secs(6 * 60)).await;
    let next = status().await.unwrap();
    assert_ne!(
        first["result"]["structuredContent"]["host_capabilities"]["client_scope"],
        next["result"]["structuredContent"]["host_capabilities"]["client_scope"]
    );
    dispatcher.retire().await;
    control.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn same_session_expiry_renews_fresh_reads_only() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let host = LocalHost::new(control.clone());
    let dispatcher = Dispatcher::new(&host);
    let status = || dispatcher.dispatch(call(1, "session_status", json!({})));
    let observe = || dispatcher.dispatch(call(2, "desktop_observe", json!({})));
    let first = status().await.unwrap();
    let old = &first["result"]["structuredContent"];
    assert_eq!(observe().await.unwrap()["result"]["isError"], false);
    let idle = Duration::from_secs(15 * 60 + 1);
    tokio::time::advance(idle).await;
    let expired = dispatcher
        .dispatch(call(
            3,
            "desktop_act",
            json!({"request_id":"1","action":{"text":"never retry"}}),
        ))
        .await
        .unwrap();
    assert_eq!(expired["error"]["code"], -32000, "{expired}");
    assert!(io.applied.lock().unwrap().is_empty());
    let image = observe().await.unwrap();
    assert_eq!(image["result"]["isError"], false, "{image}");
    let second = status().await.unwrap();
    let fresh = &second["result"]["structuredContent"];
    assert_eq!(old["session_id"], fresh["session_id"]);
    assert_ne!(
        old["host_capabilities"]["client_scope"],
        fresh["host_capabilities"]["client_scope"]
    );
    tokio::time::advance(idle).await;
    let third = status().await.unwrap();
    assert_ne!(
        third["result"]["structuredContent"]["host_capabilities"]["client_scope"],
        fresh["host_capabilities"]["client_scope"]
    );
    let no_view = dispatcher
        .dispatch(call(
            4,
            "desktop_act",
            json!({"request_id":"2","action":{"text":"stale"}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        no_view["error"]["message"],
        "Observe before a scoped action"
    );
    assert!(io.applied.lock().unwrap().is_empty());
    dispatcher.retire().await;
}

#[tokio::test]
async fn session_reset_renegotiates_registration_and_forgets_views_and_replay_sources() {
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let dir = tempfile::tempdir().unwrap();
        let (server, ipc) = ipc_peer(&control, dir.path());
        let listener = remote.then(|| spawn_ipc_server(ipc.endpoint(), server.clone()).unwrap());
        let host: Box<dyn Host> = if remote {
            Box::new(IpcHost::new(ipc))
        } else {
            Box::new(LocalHost::new(control.clone()))
        };
        let dispatcher = Dispatcher::new(host.as_ref());
        let status = || dispatcher.dispatch(call(1, "session_status", json!({})));
        let first = status().await.unwrap();
        let old = &first["result"]["structuredContent"];
        let crop = dispatcher
            .dispatch(call(
                2,
                "desktop_observe",
                json!({"roi":{"x":0,"y":10,"width":40,"height":20}}),
            ))
            .await
            .unwrap();
        assert_eq!(crop["result"]["isError"], false, "{crop}");
        let act = call(
            3,
            "desktop_act",
            json!({"request_id":"1","action":{"text":"once"}}),
        );
        let initial = dispatcher.dispatch(act.clone()).await.unwrap();
        assert_eq!(initial["result"]["isError"], false, "{initial}");

        host.reset_session().await.unwrap();
        // Never replay a mutation under a replacement registration.
        let expired = dispatcher
            .dispatch(call(
                4,
                "desktop_act",
                json!({"request_id":"2","action":{"begin_turn":{}}}),
            ))
            .await
            .unwrap();
        assert_eq!(expired["error"]["code"], -32000, "{expired}");
        let second = status().await.unwrap();
        let fresh = &second["result"]["structuredContent"];
        assert_ne!(fresh["session_id"], old["session_id"]);
        assert_ne!(
            fresh["host_capabilities"]["client_scope"],
            old["host_capabilities"]["client_scope"]
        );
        let stale = dispatcher.dispatch(act.clone()).await.unwrap();
        assert_eq!(
            stale["error"]["message"], "Observe before a scoped action",
            "{stale}"
        );
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        let observe = || dispatcher.dispatch(call(4, "desktop_observe", json!({})));
        let image = observe().await.unwrap();
        assert_eq!(
            image["result"]["content"][1]["mimeType"], "image/jpeg",
            "{image}"
        );
        let next = dispatcher.dispatch(act).await.unwrap();
        assert_eq!(next["result"]["isError"], false, "{next}");
        assert_eq!(io.applied.lock().unwrap().len(), 2);

        // A fresh image read must also work without an intervening status tool call.
        host.reset_session().await.unwrap();
        let image = observe().await.unwrap();
        assert_eq!(
            image["result"]["content"][1]["mimeType"], "image/jpeg",
            "{image}"
        );
        dispatcher.retire().await;
        control.stop().await.unwrap();
        if let Some(listener) = listener {
            server.cancellation_token().cancel();
            listener.await.unwrap().unwrap();
        }
    }
}

#[tokio::test]
async fn only_the_selected_mcp_client_can_take_a_hud_command() {
    use deskdive::overlay::OverlayEvent;

    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let local = LocalHost::new(control.clone());
    let dir = tempfile::tempdir().unwrap();
    let (server, ipc) = ipc_peer(&control, dir.path());
    let listener = spawn_ipc_server(ipc.endpoint(), server.clone()).unwrap();
    let remote = IpcHost::new(ipc);
    let selected = Dispatcher::new(&remote);
    let other = Dispatcher::new(&local);
    let status = other
        .dispatch(call(1, "session_status", json!({})))
        .await
        .unwrap();
    assert_eq!(
        status["result"]["structuredContent"]["host_capabilities"]["operations"]["take_command"],
        true
    );
    let start = selected
        .dispatch(call(
            1,
            "desktop_act",
            json!({"action":{"begin_turn":{}},"request_id":"1"}),
        ))
        .await
        .unwrap();
    assert!(
        start["result"]["structuredContent"]["state"]["begun"].is_object(),
        "{start}"
    );
    control.begin_edit().await.unwrap();
    let text = "check the latest draft";
    io.hud.push(OverlayEvent::SubmitCommand(text.into()));
    tokio::time::timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state == SessionState::Editing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let take = |id| {
        call(
            id,
            "session_status",
            json!({"take_command":true,"request_id":id.to_string()}),
        )
    };
    let empty = json!({"command":null});
    let unselected = other.dispatch(take(2)).await.unwrap();
    assert_eq!(
        unselected["result"]["structuredContent"]["state"], empty,
        "{unselected}"
    );
    assert!(!unselected.to_string().contains(text));
    let status = selected
        .dispatch(call(2, "session_status", json!({})))
        .await
        .unwrap();
    assert!(!status.to_string().contains(text));
    for invalid in [
        json!({"take_command":true}),
        json!({"take_command":true,"request_id":"2","get_result":"1"}),
        json!({"take_command":false,"request_id":"2"}),
    ] {
        let rejected = selected
            .dispatch(call(2, "session_status", invalid))
            .await
            .unwrap();
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    }
    let taken = selected.dispatch(take(2)).await.unwrap();
    assert_eq!(
        taken["result"]["structuredContent"],
        json!({"request_id":"2","state":{"command":text}}),
        "{taken}"
    );
    assert_eq!(selected.dispatch(take(2)).await.unwrap(), taken);
    let lookup = selected
        .dispatch(call(4, "session_status", json!({"get_result":"2"})))
        .await
        .unwrap();
    assert_eq!(lookup["result"], taken["result"]);
    let next = selected.dispatch(take(3)).await.unwrap();
    assert_eq!(next["result"]["structuredContent"]["state"], empty);
    assert!(io.brain_inputs.lock().unwrap().is_empty());
    assert!(io.applied.lock().unwrap().is_empty());
    selected.retire().await;
    other.retire().await;
    control.stop().await.unwrap();
    server.cancellation_token().cancel();
    listener.await.unwrap().unwrap();
}

#[tokio::test]
async fn semantic_only_rejects_each_image_selector_before_any_host_request() {
    use deskdive::daemon::{DaemonIpc, IpcRequest, IpcResponse};

    struct NoRequests;
    impl DaemonIpc for NoRequests {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            panic!("invalid semantic selector reached IPC: {request:?}")
        }
    }

    let requests: Vec<_> = [
        json!({"monitor_id":"left"}),
        json!({"roi":{"x":0,"y":10,"width":20,"height":20}}),
        json!({"max_size":[20,20]}),
        json!({"since_observation_id":1}),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, mut args)| {
        args["include_image"] = false.into();
        call(index as i64 + 1, "desktop_observe", args)
    })
    .collect();
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.status().await.unwrap();
    let local = exchange(&control, &requests).await;
    let mut output = Vec::new();
    serve_rw_over_ipc(
        Arc::new(NoRequests),
        request_lines(&requests).as_slice(),
        &mut output,
    )
    .await
    .unwrap();
    assert_eq!(parse_frames(&output), local);
    assert_eq!(local.len(), requests.len());
    for reply in local {
        assert_eq!(reply["error"]["code"], -32602);
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("include_image=true")
        );
    }
    assert_eq!(control.status().await.unwrap(), before);
    assert!(!io.trace.lock().unwrap().contains(&"observe"));
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[tokio::test]
async fn semantic_only_negotiation_never_falls_back_to_images_or_replaces_a_crop() {
    use deskdive::{
        daemon::{DaemonIpc, ExternalIpcRequest, IpcRequest, IpcResponse},
        desktop::{SemanticSnapshot, WindowIdentity, semantic::SemanticNode},
        host::{ExternalReply, ExternalRequest},
    };
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Mode {
        Legacy,
        MissingFlag,
        Unsupported,
        UnavailableSnapshot,
        Snapshot,
    }
    struct Peer {
        server: DaemonServer,
        mode: Mode,
        requests: Mutex<Vec<IpcRequest>>,
    }
    impl DaemonIpc for Peer {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            Box::pin(async move {
                self.requests.lock().unwrap().push(request.clone());
                match &request {
                    IpcRequest::External(ExternalIpcRequest {
                        request: ExternalRequest::RegisterClient,
                        ..
                    }) if self.mode == Mode::Legacy => {
                        return Err(std::io::ErrorKind::UnexpectedEof.into());
                    }
                    IpcRequest::External(ExternalIpcRequest {
                        request: ExternalRequest::RegisterClient,
                        ..
                    }) => {
                        let IpcResponse::External(ExternalReply::Registered(mut caps)) =
                            self.server.request(request).await
                        else {
                            panic!("expected host registration")
                        };
                        caps.operations.semantic_only =
                            matches!(self.mode, Mode::UnavailableSnapshot | Mode::Snapshot);
                        if self.mode == Mode::MissingFlag {
                            let mut old = serde_json::to_value(caps).unwrap();
                            old["operations"]
                                .as_object_mut()
                                .unwrap()
                                .remove("semantic_only");
                            caps = serde_json::from_value(old).unwrap();
                        }
                        return Ok(IpcResponse::External(ExternalReply::Registered(caps)));
                    }
                    IpcRequest::External(ExternalIpcRequest {
                        request:
                            ExternalRequest::Observe {
                                client,
                                include_image: false,
                                monitor_id,
                                roi,
                                max_size,
                                since_observation_id,
                            },
                        ..
                    }) => {
                        assert!(
                            monitor_id.is_none()
                                && roi.is_none()
                                && max_size.is_none()
                                && since_observation_id.is_none()
                        );
                        if self.mode == Mode::UnavailableSnapshot {
                            return Ok(IpcResponse::Error {
                                code: "unavailable".into(),
                                message: "semantic_only unavailable".into(),
                            });
                        }
                        assert_eq!(self.mode, Mode::Snapshot);
                        // A deterministic semantic adapter reply at the IPC boundary.
                        // It uses a real Owner registration without traversing the test
                        // runner's desktop accessibility tree.
                        let access = self
                            .server
                            .control()
                            .observation_access(*client)
                            .await
                            .unwrap();
                        return Ok(IpcResponse::External(ExternalReply::Semantic(
                            SemanticSnapshot {
                                binding: access.binding.reference,
                                sampled_mono_us: 42,
                                topology_revision: access.topology_revision,
                                window: WindowIdentity {
                                    id: "draft".into(),
                                    app: Some("Editor".into()),
                                    process_id: None,
                                    lifetime: None,
                                },
                                nodes: vec![SemanticNode {
                                    id: 1,
                                    parent: None,
                                    role: "window".into(),
                                    protected: false,
                                    name: Some("Draft".into()),
                                    bounds: None,
                                }],
                                truncated: false,
                            },
                        )));
                    }
                    IpcRequest::ObserveSince { .. } if self.mode == Mode::Legacy => {
                        return Ok(IpcResponse::Error {
                            code: "protocol_mismatch".into(),
                            message: "legacy observe".into(),
                        });
                    }
                    _ => {}
                }
                Ok(self.server.request(request).await)
            })
        }
    }

    for mode in [
        Mode::Legacy,
        Mode::MissingFlag,
        Mode::Unsupported,
        Mode::UnavailableSnapshot,
        Mode::Snapshot,
    ] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let dir = tempfile::tempdir().unwrap();
        let (server, _) = ipc_peer(&control, dir.path());
        let peer = Arc::new(Peer {
            server: server.clone(),
            mode,
            requests: Mutex::default(),
        });
        let host = IpcHost::new(peer.clone());
        let dispatcher = Dispatcher::new(&host);
        let assert_semantic_reply = |reply: &Value| {
            if mode == Mode::Snapshot {
                let result = &reply["result"];
                assert_eq!(result["isError"], false, "{reply}");
                assert_eq!(result["content"].as_array().unwrap().len(), 1);
                assert_eq!(result["content"][0]["type"], "text");
                let data = &result["structuredContent"];
                let snapshot: SemanticSnapshot =
                    serde_json::from_value(data["semantic"].clone()).unwrap();
                assert_eq!(snapshot.sampled_mono_us, 42);
                assert_eq!(snapshot.nodes[0].name.as_deref(), Some("Draft"));
                assert_eq!(data, &json!({"semantic":snapshot}));
            } else {
                assert_eq!(reply["error"]["code"], -32000, "{mode:?}: {reply}");
                assert!(reply.get("result").is_none());
            }
        };

        let initial = control.status().await.unwrap();
        let semantic = dispatcher
            .dispatch(call(1, "desktop_observe", json!({"include_image":false})))
            .await
            .unwrap();
        assert_semantic_reply(&semantic);
        assert_eq!(control.status().await.unwrap(), initial);
        assert!(!io.trace.lock().unwrap().contains(&"observe"));
        assert_eq!(server.host().jpeg_encodes(), 0);
        assert!(peer.requests.lock().unwrap().iter().all(|request| matches!(
            request,
            IpcRequest::StatusCurrent
                | IpcRequest::External(ExternalIpcRequest {
                    request: ExternalRequest::RegisterClient
                        | ExternalRequest::Observe {
                            include_image: false,
                            ..
                        },
                    ..
                })
        )));

        let status = dispatcher
            .dispatch(call(2, "session_status", json!({})))
            .await
            .unwrap();
        let caps = &status["result"]["structuredContent"]["host_capabilities"];
        if mode == Mode::Legacy {
            assert!(caps.is_null());
        } else {
            assert_eq!(
                caps["operations"]["semantic_only"],
                matches!(mode, Mode::UnavailableSnapshot | Mode::Snapshot)
            );
        }

        let crop = dispatcher
            .dispatch(call(
                3,
                "desktop_observe",
                json!({"roi":{"x":0,"y":10,"width":40,"height":20}}),
            ))
            .await
            .unwrap();
        assert_eq!(
            crop["result"]["content"][1]["mimeType"], "image/jpeg",
            "{crop}"
        );
        let before = control.status().await.unwrap();
        let encodes = server.host().jpeg_encodes();
        let calls = peer.requests.lock().unwrap().len();
        let semantic = dispatcher
            .dispatch(call(4, "desktop_observe", json!({"include_image":false})))
            .await
            .unwrap();
        assert_semantic_reply(&semantic);
        {
            let requests = peer.requests.lock().unwrap();
            // Only registered peers have Session-scoped capabilities. A
            // legacy peer has already rejected the registration protocol.
            let suffix = match &requests[calls..] {
                [] if mode == Mode::Legacy => &requests[calls..],
                [IpcRequest::StatusCurrent, rest @ ..] if mode != Mode::Legacy => rest,
                other => panic!("unexpected semantic requests for {mode:?}: {other:?}"),
            };
            if matches!(mode, Mode::UnavailableSnapshot | Mode::Snapshot) {
                assert!(
                    matches!(
                        suffix,
                        [IpcRequest::External(ExternalIpcRequest {
                            request: ExternalRequest::Observe { client, include_image: false, .. },
                            ..
                        })] if json!(client) == caps["client_scope"]
                    ),
                    "{suffix:?}"
                );
            } else {
                assert!(suffix.is_empty(), "{suffix:?}");
            }
        }
        assert_eq!(io.captures.load(Ordering::Relaxed), 1);
        assert_eq!(server.host().jpeg_encodes(), encodes);
        assert_eq!(control.status().await.unwrap(), before);
        let rejected = dispatcher
            .dispatch(point_scroll("automatic", true))
            .await
            .unwrap();
        assert_eq!(rejected["error"]["code"], -32602);
        assert!(io.applied.lock().unwrap().is_empty());
        let image = dispatcher
            .dispatch(call(5, "desktop_observe", json!({"include_image":true})))
            .await
            .unwrap();
        assert_eq!(image["result"]["content"][1]["mimeType"], "image/jpeg");
        assert_eq!(io.captures.load(Ordering::Relaxed), 2);
        if mode == Mode::Snapshot {
            host.reset_session().await.unwrap();
            let semantic = dispatcher
                .dispatch(call(6, "desktop_observe", json!({"include_image":false})))
                .await
                .unwrap();
            assert_semantic_reply(&semantic);
            assert_eq!(io.captures.load(Ordering::Relaxed), 2);
        }
        dispatcher.retire().await;
        control.stop().await.unwrap();
    }
}

fn point_scroll(post_action: &str, return_observation: bool) -> Value {
    call(
        2,
        "desktop_act",
        json!({
            "action":{"scroll":{"target":{"point":{"x":0.25,"y":0.5}},"delta":1}},
            "post_action":post_action, "return_observation":return_observation
        }),
    )
}

#[tokio::test]
async fn point_feedback_is_independent_of_verification_on_both_transports() {
    for remote in [false, true] {
        for (policy, status) in [("automatic", "verified"), ("client_managed", "executed")] {
            for requested in [false, true] {
                let io = Arc::new(Harness::default());
                let control = io.start().await;
                let requests = [
                    call(1, "desktop_observe", json!({})),
                    point_scroll(policy, requested),
                ];
                let replies = exchange_on(&control, remote, &requests).await;
                let result = &replies[1]["result"];
                assert_eq!(result["isError"], false, "{}", replies[1]);
                let content = result["content"].as_array().unwrap();
                let data: Value =
                    serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
                assert_eq!(data["status"], status);
                assert!(data["timings"]["execution_ms"].is_u64());
                if policy == "automatic" {
                    assert_eq!(data["verdict"]["confirmed"]["reason"], "matched");
                    assert_eq!(data["observation_id"], 2);
                } else {
                    assert!(data.get("verdict").is_none());
                    assert_eq!(data["observation_id"], 1);
                }
                assert_eq!(io.applied.lock().unwrap().len(), 1);
                assert_eq!(
                    io.checks.lock().unwrap().len(),
                    usize::from(policy == "automatic")
                );
                assert_eq!(
                    io.captures.load(Ordering::Relaxed),
                    1 + u64::from(requested || policy == "automatic"),
                    "verification and inline feedback must share one post-action capture"
                );
                if requested {
                    assert!(result.get("structuredContent").is_none());
                    assert_eq!(data["observation"]["observation_id"], 2);
                    assert_eq!(data["observation"]["bounds"]["x"], -20);
                    assert_eq!(content.len(), 2);
                    assert_eq!(content[1]["mimeType"], "image/jpeg");
                    let jpeg = STANDARD
                        .decode(content[1]["data"].as_str().unwrap())
                        .unwrap();
                    assert_eq!(
                        image::load_from_memory(&jpeg)
                            .unwrap()
                            .to_rgb8()
                            .dimensions(),
                        (64, 48)
                    );
                } else {
                    assert_eq!(content.len(), 1);
                    assert_eq!(result["structuredContent"], data);
                    assert!(data.get("observation").is_none());
                }
            }
        }
    }
}

#[tokio::test]
async fn oversized_post_frame_omits_only_the_image_and_preserves_the_verdict() {
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let mut after = control.observe(Default::default()).await.unwrap();
        // A valid raster larger than the desktop's 64 MiB frame budget.
        after.frame = Arc::new(image::RgbaImage::new(4097, 4096));
        io.observations.lock().unwrap().push_back(after);
        let replies = exchange_on(&control, remote, &[point_scroll("automatic", true)]).await;
        let result = &replies[0]["result"];
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        let data = &result["structuredContent"];
        assert_eq!(data["status"], "verified");
        assert_eq!(data["verdict"]["confirmed"]["reason"], "matched");
        assert_eq!(data["observation_id"], 2);
        assert!(data["observation_error"].is_string());
        assert_eq!(data["retryable"], false);
        assert_eq!(io.applied.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn missing_post_capture_keeps_the_receipt_and_never_retries() {
    for remote in [false, true] {
        for policy in ["automatic", "client_managed"] {
            let io = Arc::new(Harness::default());
            let control = io.start().await;
            let before = control.observe(Default::default()).await.unwrap();
            io.fail_capture
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let replies = exchange_on(&control, remote, &[point_scroll(policy, true)]).await;
            let result = &replies[0]["result"];
            let data = &result["structuredContent"];
            assert_eq!(data["status"], "applied_unverified", "{result}");
            assert_eq!(data["observation_id"], before.observation_id);
            assert!(data["timings"]["execution_ms"].is_u64());
            assert_eq!(data["retryable"], false);
            assert!(data["observation_error"].is_string());
            assert!(data.get("verdict").is_none());
            assert!(data["reason"].as_str().unwrap().contains("Capture failed"));
            assert_eq!(result["content"].as_array().unwrap().len(), 1);
            assert_eq!(result["isError"], false);
            assert_eq!(io.applied.lock().unwrap().len(), 1);
            assert_eq!(
                io.trace
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|&&s| s == "observe")
                    .count(),
                2
            );
        }
    }
}

fn semantic(id: i64, intent: &str, target: &str, expected_effect: &str) -> Value {
    call(
        id,
        "desktop_act",
        json!({"update":{"semantic_action":{
            "intent":intent,"target":target,"expected_effect":expected_effect
        }}}),
    )
}

async fn attached(control: &ControlHandle, request: Value) -> Value {
    let line = format!("{request}\n");
    let mut output = Vec::new();
    serve_rw_attached(control.clone(), line.as_bytes(), &mut output)
        .await
        .unwrap();
    serde_json::from_slice(&output).unwrap()
}

async fn assert_invalid_before_submit(requests: &[Value]) {
    use deskdive::{
        config::AppConfig,
        daemon::{DaemonIpc, DaemonServer, IpcRequest, IpcResponse},
        mcp::serve_rw_over_ipc,
        telemetry::JsonlLedger,
    };

    // A downstream rejection would look identical to the client. Permit only status reads.
    struct StatusOnly(DaemonServer);
    impl DaemonIpc for StatusOnly {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            assert!(
                matches!(request, IpcRequest::Status | IpcRequest::StatusCurrent),
                "unexpected dispatch: {request:?}"
            );
            Box::pin(async move { Ok(self.0.request(request).await) })
        }
    }

    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new(
        control.clone(),
        io.clone(),
        dir.path().join("app.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("logs")).unwrap(),
    )
    .unwrap();
    let ipc = Arc::new(StatusOnly(server));
    let before = control.status().await.unwrap();
    let scenes = io.scenes.lock().unwrap().len();
    let replies = exchange(&control, requests).await;
    assert_eq!(replies.len(), requests.len());
    for (request, reply) in requests.iter().zip(replies) {
        assert_eq!(reply["id"], request["id"]);
        assert_eq!(reply["error"]["code"], -32602, "{request} -> {reply}");
        let mut out = Vec::new();
        serve_rw_over_ipc(ipc.clone(), format!("{request}\n").as_bytes(), &mut out)
            .await
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), reply);
    }
    assert_eq!(control.status().await.unwrap(), before);
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(!io.trace.lock().unwrap().contains(&"observe"));
    assert_eq!(io.scenes.lock().unwrap().len(), scenes);
}

#[tokio::test]
async fn mcp_rejects_invalid_actions_before_submission() {
    let target = json!({"point":{"x":0.0,"y":1.0}});
    let scroll = |delta| json!({"scroll":{"target":target,"delta":delta}});
    let mut requests = Vec::new();
    for action in [
        scroll(0),
        scroll(-21),
        scroll(21),
        json!({"click":{"target":target,"button":"left","count":0}}),
        json!({"move":{"target":{"point":{"x":-0.01,"y":0.5}}}}),
        json!({"move":{"target":{"point":{"x":0.5,"y":1.01}}}}),
        json!({"key":{"chord":[]}}),
    ] {
        for args in [
            json!({"action":action}),
            json!({"update":{"ready":action}}),
            json!({"action":action, "post_action":"client_managed"}),
            json!({"update":{"ready":action}, "return_observation":true}),
        ] {
            requests.push(call(requests.len() as i64, "desktop_act", args));
        }
    }
    assert_invalid_before_submit(&requests).await;
}

#[tokio::test]
async fn non_default_options_are_only_for_mcp_point_moves_clicks_and_scrolls() {
    let point = json!({"point":{"x":0.25,"y":0.5}});
    let movement = json!({"move":{"target":point}});
    let mut requests = vec![
        call(
            1,
            "desktop_act",
            json!({"action":movement, "post_action":"fast"}),
        ),
        call(
            2,
            "desktop_act",
            json!({"action":movement, "return_observation":null}),
        ),
        call(
            3,
            "overlay_annotate",
            json!({"shapes":[], "return_observation":true}),
        ),
        call(
            4,
            "desktop_observe",
            json!({"post_action":"client_managed"}),
        ),
    ];
    for update in [
        json!({"ready":{"move":{"target":{"query":"File"}}}}),
        json!({"ready":{"text":"type"}}),
        json!({"ready":{"drag":{"from":point,"to":point}}}),
        json!({"block":[{"type_text":{"text":"one"}},{"type_text":{"text":"two"}}]}),
        json!({"semantic_action":{"intent":"launch_app","target":"Notes","expected_effect":"opened"}}),
    ] {
        requests.push(call(
            requests.len() as i64 + 1,
            "desktop_act",
            json!({"update":update, "post_action":"client_managed"}),
        ));
        requests.push(call(
            requests.len() as i64 + 1,
            "desktop_act",
            json!({"update":update, "return_observation":true}),
        ));
    }
    assert_invalid_before_submit(&requests).await;
}

#[tokio::test]
async fn a_returned_post_frame_is_the_next_implicit_action_target() {
    let target = json!({"point":{"x":0.25,"y":0.5}});
    let requests = [
        call(1, "desktop_observe", json!({})),
        call(
            2,
            "desktop_act",
            json!({
                "update":{"ready":{"move":{"target":target}}}, "return_observation":true
            }),
        ),
        call(
            3,
            "desktop_act",
            json!({
                "action":{"click":{"target":target,"button":"left","count":1}}, "post_action":"client_managed"
            }),
        ),
    ];
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let replies = exchange_on(&control, remote, &requests).await;
        let meta: Value =
            serde_json::from_str(replies[1]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let id = meta["observation"]["observation_id"].as_u64().unwrap();
        assert_eq!(id, 2);
        let click = &replies[2]["result"]["structuredContent"];
        assert_eq!(click["status"], "executed", "{click}");
        assert_eq!(click["observation_id"], id);
        assert_eq!(io.applied.lock().unwrap()[1].0, id);
    }
}

#[tokio::test]
async fn correlated_mcp_actions_replay_the_original_source_and_reject_changed_payloads() {
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let requests = [
            call(1, "desktop_observe", json!({})),
            call(
                2,
                "desktop_act",
                json!({"request_id":"1","action":{"text":"once"}}),
            ),
            call(3, "session_status", json!({"get_result":"1"})),
            call(4, "desktop_observe", json!({})),
            // The legacy action and ready-update forms normalize to the same
            // canonical mutation. The omitted source was fixed on first use.
            call(
                5,
                "desktop_act",
                json!({"request_id":"1","update":{"ready":{"text":"once"}}}),
            ),
            call(
                6,
                "desktop_act",
                json!({"request_id":"1","action":{"text":"different"}}),
            ),
            call(7, "session_status", json!({"get_result":"1"})),
        ];
        let replies = exchange_on(&control, remote, &requests).await;
        let applied = &replies[1]["result"];
        assert_eq!(
            applied["structuredContent"]["status"], "executed",
            "{applied}"
        );
        assert_eq!(applied["structuredContent"]["observation_id"], 1);
        let fresh: Value =
            serde_json::from_str(replies[3]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert!(fresh["observation_id"].as_u64().unwrap() > 1);
        for index in [2, 4, 6] {
            assert_eq!(&replies[index]["result"], applied);
        }
        assert_eq!(replies[5]["result"]["isError"], true);
        assert_eq!(
            replies[5]["result"]["structuredContent"]["state"],
            json!({"refused":"idempotency_conflict"})
        );
        assert_eq!(
            io.applied.lock().unwrap().as_slice(),
            &[(1, Primitive::Text("once".into()))]
        );
        assert_eq!(control.status().await.unwrap().grant_owner, None);
        control.stop().await.unwrap();
    }
}

#[tokio::test]
async fn mcp_rejects_blank_semantic_fields_before_submission() {
    assert_invalid_before_submit(&[
        semantic(1, "  ", "Notes", "focused"),
        semantic(2, "focus_window", "\t", "focused"),
        semantic(3, "focus_window", "Notes", "\n"),
        semantic(4, "clipboard_paste", "", " "),
    ])
    .await;
}

#[tokio::test]
async fn mcp_rejects_malformed_shapes_before_submission() {
    let point = json!({"x":0.5,"y":0.5});
    let first = json!({"label":{"at":point,"text":"valid"}});
    let mut requests = Vec::new();
    for shape in [
        json!({"circle":{"center":point,"radius_px":0}}),
        json!({"box":{"bounds":{"x":0,"y":0,"width":0,"height":10}}}),
        json!({"arrow":{"from":point,"to":{"x":1.1,"y":0.5}}}),
        json!({"label":{"at":point,"text":" "}}),
        json!({"circle":{"center":point}}),
    ] {
        requests.push(call(
            requests.len() as i64,
            "desktop_act",
            json!({"action":shape}),
        ));
        requests.push(call(
            requests.len() as i64,
            "overlay_annotate",
            json!({"shapes":[first,shape]}),
        ));
    }
    assert_invalid_before_submit(&requests).await;
}

#[tokio::test]
async fn mcp_accepts_scroll_limits_edge_points_and_empty_clipboard_target() {
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.execution_mode = ExecutionMode::DryRun;
    let control = io.start_with_config(cfg).await;
    let target = json!({"point":{"x":0.0,"y":1.0}});
    let scroll = |id, delta| {
        let action = json!({"scroll":{"target":target,"delta":delta}});
        call(id, "desktop_act", json!({"action":action}))
    };
    let requests = [
        scroll(1, -20),
        scroll(2, -1),
        scroll(3, 1),
        scroll(4, 20),
        semantic(5, "clipboard_paste", "", "pasted"),
    ];
    let replies = exchange(&control, &requests).await;
    assert_eq!(replies.len(), requests.len());
    for reply in replies {
        assert_eq!(
            reply["result"]["structuredContent"]["status"], "planned",
            "{reply}"
        );
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mcp_rejects_still_export_before_submission() {
    for name in ["save_screenshot", "still_export"] {
        let step = json!({(name):{}});
        let block = json!({"block":[{"type_text":{"text":"first"}},step]});
        let padded = format!(" {} ", name.to_ascii_uppercase());
        assert_invalid_before_submit(&[
            call(1, name, json!({})),
            call(2, "desktop_act", json!({"action":name})),
            call(3, "desktop_act", json!({"action":step})),
            call(4, "desktop_act", json!({"update":name})),
            call(5, "desktop_act", json!({"update":step})),
            call(6, "desktop_act", json!({"update":{"ready":step}})),
            call(7, "desktop_act", json!({"update":{"block":[name]}})),
            call(8, "desktop_act", json!({"update":block})),
            call(
                9,
                "desktop_act",
                json!({"action":{"text":"first"}, (name):{}}),
            ),
            semantic(10, name, "screen", "saved"),
            semantic(11, &padded, "screen", "saved"),
        ])
        .await;
    }
}

#[tokio::test]
async fn attached_mcp_declines_conflicting_actions_but_keeps_status_and_stop_available() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let _voice = control
        .acquire_grant(GrantOwner::Voice, None)
        .await
        .unwrap()
        .unwrap();
    for request in [
        call(1, "desktop_act", json!({"action":{"text":"busy"}})),
        call(
            2,
            "desktop_act",
            json!({"update":{"ready":{"text":"busy"}}}),
        ),
        call(3, "overlay_annotate", json!({"shapes":[]})),
    ] {
        let reply = attached(&control, request).await;
        assert_eq!(reply["error"]["code"], -32002);
        assert_eq!(
            reply["error"]["data"],
            json!({"state":"busy","owner":"voice"})
        );
    }
    let status = attached(&control, call(4, "session_status", json!({}))).await;
    assert!(status["result"]["structuredContent"]["state"].is_string());
    assert_eq!(
        control.status().await.unwrap().grant_owner,
        Some(GrantOwner::Voice)
    );
    assert!(io.applied.lock().unwrap().is_empty());
    let stop = attached(&control, call(5, "session_stop", json!({}))).await;
    assert_eq!(stop["result"]["structuredContent"]["state"], "terminated");
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    let reply = attached(&control, call(6, "session_resume", json!({}))).await;
    assert_blocked(&reply, "terminated");
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test]
async fn attached_resume_cannot_end_editing_or_reverse_physical_takeover_during_review() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.begin_edit().await.unwrap();
    let resume = call(1, "session_resume", json!({}));
    assert_blocked(&attached(&control, resume.clone()).await, "editing");
    assert_eq!(control.status().await.unwrap().state, SessionState::Editing);
    control.resume().await.unwrap();
    let review = attached(
        &control,
        call(
            2,
            "desktop_act",
            json!({"action":{"key":{"chord":["Delete"]}}}),
        ),
    )
    .await;
    assert_eq!(review["result"]["structuredContent"]["status"], "reviewing");
    io.physical(InputKind::Key {
        key: "Escape".into(),
        pressed: true,
    });
    assert_blocked(&attached(&control, resume).await, "paused");
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().grant_owner, None);
}

#[tokio::test]
async fn attached_mcp_keeps_the_grant_through_local_review_and_execution_after_disconnect() {
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.execution_mode = ExecutionMode::StepConfirm;
    let control = io.start_with_config(cfg).await;
    let dir = tempfile::tempdir().unwrap();
    let (server, client) = ipc_peer(&control, dir.path());
    let task = spawn_ipc_server(client.endpoint(), server.clone()).unwrap();
    // Each exchange closes its own MCP transport and drops its IpcHost.
    let review = ipc_exchange(client.clone(), &[point_scroll("client_managed", true)])
        .await
        .remove(0);
    let data = &review["result"]["structuredContent"];
    assert_eq!(data["status"], "reviewing");
    assert_eq!(review["result"]["content"].as_array().unwrap().len(), 1);
    assert!(data.get("observation_error").is_none());
    assert!(io.applied.lock().unwrap().is_empty());
    let id = data["review_id"].as_u64().unwrap();
    assert_eq!(
        control.status().await.unwrap().grant_owner,
        Some(GrantOwner::Mcp)
    );
    let replies = ipc_exchange(
        client,
        &[
            call(3, "session_resume", json!({})),
            call(4, "confirm_review", json!({"review_id":id})),
        ],
    )
    .await;
    assert_blocked(&replies[0], "reviewing");
    assert_eq!(replies[1]["error"]["code"], -32602);
    assert_eq!(control.status().await.unwrap().review_id, Some(id));

    let hold = io.actuator.lock().await;
    let mut outcomes = control.review_outcomes();
    io.confirm(id);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while control.status().await.unwrap().state != SessionState::Running {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        control
            .acquire_grant(GrantOwner::Cli, None)
            .await
            .unwrap()
            .err(),
        Some(GrantOwner::Mcp)
    );
    drop(hold);
    let (review_id, outcome) =
        tokio::time::timeout(std::time::Duration::from_secs(3), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(review_id, id);
    assert!(matches!(
        outcome.unwrap(),
        deskdive::control::ResultMsg::Executed { .. }
    ));
    assert!(io.checks.lock().unwrap().is_empty());
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while control.status().await.unwrap().grant_owner.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn implicit_mcp_actions_use_the_client_capture_during_model_dialogue() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("inspect".into()).await.unwrap();
    let model_id = control.status().await.unwrap().observation_id.unwrap();
    let messages = exchange(
        &control,
        &[
            call(1, "desktop_observe", json!({})),
            call(2, "desktop_act", json!({"action":{"text":"manual"}})),
        ],
    )
    .await;
    let meta: Value = serde_json::from_str(
        messages[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let client_id = meta["observation_id"].as_u64().unwrap();
    assert_ne!(model_id, client_id);
    assert_eq!(
        messages[1]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(
        io.applied.lock().unwrap().as_slice(),
        &[(client_id, Primitive::Text("manual".into()))]
    );
    control.stop().await.unwrap();
}

#[tokio::test]
async fn observe_returns_a_jpeg_and_an_envelope_that_fences_act_and_annotate() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(&control, &[call(1, "desktop_observe", json!({}))]).await;
    let result = &replies[0]["result"];
    assert!(result.get("structuredContent").is_none());
    assert_eq!(result["content"][1]["mimeType"], "image/jpeg");
    let jpeg = STANDARD
        .decode(result["content"][1]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .unwrap()
            .to_rgba8()
            .dimensions(),
        (64, 48)
    );
    let meta: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(meta["bounds"]["x"], -20);
    let header = &meta["envelope"];
    assert_eq!(header["observation_id"], 1);
    let replies = exchange(&control, &[
        call(2,"overlay_annotate",json!({"envelope":header,"shapes":[{"circle":{"center":{"x":0.2,"y":0.4},"radius_px":12.}}]})),
        call(3,"desktop_act",json!({"envelope":header,"action":{"text":"old"}})),
        call(4,"desktop_act",json!({"action":{"text":"new"}})),
        call(5,"session_status",json!({})),
    ]).await;
    assert_eq!(
        replies[0]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(replies[1]["result"]["structuredContent"]["status"], "nack");
    assert_eq!(
        replies[2]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(
        replies[3]["result"]["structuredContent"]["scene_revision"],
        1
    );
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(1, Primitive::Text("new".into()))]
    );
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
}

fn assert_blocked(response: &Value, state: &str) {
    let error = &response["error"];
    assert_eq!(error["code"], -32001);
    assert_eq!(error["data"]["state"], state);
    assert_eq!(error["message"], ERR_MCP_BLOCKED.replace("{}", state));
}

#[tokio::test]
async fn unchanged_observations_refresh_the_envelope_without_resending_pixels() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[
            call(1, "desktop_observe", json!({})),
            call(2, "desktop_observe", json!({"since_observation_id":1})),
            call(3, "desktop_observe", json!({"since_observation_id":2})),
            call(4, "desktop_observe", json!({"since_observation_id":1})),
        ],
    )
    .await;
    for (id, reply) in [(2, &replies[1]), (3, &replies[2])] {
        let result = &reply["result"];
        let meta = &result["structuredContent"];
        assert_eq!(meta["status"], "unchanged");
        assert_eq!(meta["observation_id"], id);
        assert_eq!(meta["envelope"]["observation_id"], id);
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        assert_eq!(result["content"][0]["type"], "text");
    }
    assert_eq!(replies[3]["result"]["content"][1]["mimeType"], "image/jpeg");
    // A new transport has not seen this capture, even when it shares the owner.
    let next = exchange(
        &control,
        &[call(
            5,
            "desktop_observe",
            json!({"since_observation_id":4}),
        )],
    )
    .await;
    assert_eq!(next[0]["result"]["content"][1]["mimeType"], "image/jpeg");
}

#[tokio::test]
async fn observe_crops_virtual_pixels_before_resizing_and_preserves_action_bounds() {
    let bounds = Rect {
        x: -80,
        y: 10,
        width: 80,
        height: 40,
    };
    let desktop = Arc::new(
        FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "left".into(),
            bounds,
            scale_factor: 2.0,
            primary: true,
            work_area: None,
        }])
        .unwrap(),
    );
    let frame = image::RgbaImage::from_fn(80, 40, |x, _| {
        if x < 40 {
            image::Rgba([255, 0, 0, 255])
        } else {
            image::Rgba([0, 255, 0, 255])
        }
    });
    desktop.set_frame(frame).unwrap();
    let io = Arc::new(Recorder::default());
    let control = io.start_with(desktop, io.io.clone()).await;
    let roi = json!({"x":-40,"y":10,"width":40,"height":20});
    let replies = exchange(&control, &[
        call(1, "desktop_observe", json!({"monitor_id":"left","roi":roi,"max_size":[20,20]})),
        call(2, "desktop_observe", json!({"monitor_id":"left","roi":roi,"max_size":[20,20],"since_observation_id":1})),
        call(3, "desktop_observe", json!({"monitor_id":"left","roi":{"x":-40,"y":30,"width":40,"height":20},"max_size":[20,20],"since_observation_id":2})),
    ]).await;
    let content = &replies[0]["result"]["content"];
    assert_eq!(content[1]["mimeType"], "image/jpeg");
    let jpeg = STANDARD
        .decode(content[1]["data"].as_str().unwrap())
        .unwrap();
    let pixels = image::load_from_memory(&jpeg).unwrap().to_rgb8();
    assert_eq!(pixels.dimensions(), (20, 10));
    assert!(pixels.pixels().all(|pixel| pixel[1] > 245));
    let meta: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(meta["bounds"], json!(bounds));
    assert_eq!(meta["roi"], roi);
    assert_eq!(meta["width"], 20);
    assert_eq!(meta["height"], 10);
    let viewport: ObservationViewport = serde_json::from_value(meta["viewport"].clone()).unwrap();
    assert_eq!(viewport.source.observation_id.get(), 1);
    assert_eq!(viewport.source_bounds, bounds);
    assert_eq!(viewport.source_raster, (80, 40));
    assert_eq!(
        viewport.crop,
        Rect {
            x: 40,
            y: 0,
            width: 40,
            height: 20,
        }
    );
    assert_eq!(viewport.delivered_raster, pixels.dimensions());
    assert_eq!(viewport.to_source_pixel((0, 0)).unwrap(), (-40, 10));
    assert_eq!(viewport.to_source_pixel((19, 9)).unwrap(), (-1, 29));
    assert_eq!(
        replies[1]["result"]["structuredContent"]["status"],
        "unchanged"
    );
    let unchanged: ObservationViewport =
        serde_json::from_value(replies[1]["result"]["structuredContent"]["viewport"].clone())
            .unwrap();
    assert_eq!(unchanged.source.observation_id.get(), 2);
    assert_eq!(unchanged.source.surface_id, viewport.source.surface_id);
    assert_ne!(unchanged.view_id, viewport.view_id);
    assert_eq!(unchanged.crop, viewport.crop);
    assert_eq!(unchanged.delivered_raster, viewport.delivered_raster);
    assert_eq!(unchanged.topology_revision, viewport.topology_revision);
    assert_eq!(unchanged.layout_revision, viewport.layout_revision);
    assert_eq!(replies[2]["result"]["content"][1]["mimeType"], "image/jpeg");
}

#[tokio::test]
async fn remote_resume_cannot_clear_physical_pause_or_stop() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let act = json!({"action":{"text":"example"}});
    exchange(&control, &[call(1, "desktop_act", act.clone())]).await;
    io.physical(InputKind::Key {
        key: "Escape".into(),
        pressed: true,
    });
    let resume = exchange(&control, &[call(2, "session_resume", json!({}))]).await;
    assert_blocked(&resume[0], "paused");
    let replies = exchange(
        &control,
        &[
            call(2, "desktop_act", act.clone()),
            call(3, "overlay_annotate", json!({"shapes":[]})),
            call(4, "session_status", json!({})),
            call(5, "session_stop", json!({})),
            call(6, "desktop_act", act.clone()),
            call(7, "desktop_observe", json!({})),
            call(8, "session_resume", json!({})),
            call(9, "desktop_act", act.clone()),
        ],
    )
    .await;
    assert_eq!(replies.len(), 8);
    assert_blocked(&replies[0], "paused");
    assert_blocked(&replies[1], "paused");
    assert_eq!(replies[2]["result"]["structuredContent"]["state"], "paused");
    assert_eq!(
        replies[3]["result"]["structuredContent"]["state"],
        "terminated"
    );
    assert_blocked(&replies[4], "terminated");
    assert_blocked(&replies[5], "terminated");
    assert_blocked(&replies[6], "terminated");
    assert_blocked(&replies[7], "terminated");
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    control.resume().await.unwrap();
    let resumed = exchange(&control, &[call(10, "desktop_act", act)]).await;
    assert_eq!(
        resumed[0]["result"]["structuredContent"]["status"],
        "executed"
    );
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn stale_action_and_update_schemas_always_obey_the_local_execution_mode() {
    let requests = [
        call(1, "desktop_act", json!({"action":{"text":"old client"}})),
        call(
            2,
            "desktop_act",
            json!({"update":{"ready":{"key":{"chord":["A"]}}}}),
        ),
        call(
            3,
            "desktop_act",
            json!({"update":{"semantic_action":{"intent":"focus_window","target":"Draft","expected_effect":"Draft is focused"}}}),
        ),
        call(
            4,
            "desktop_act",
            json!({"action":{"text":"bypass"},"execution_mode":"standard"}),
        ),
        call(5, "overlay_annotate", json!({"shapes":[]})),
    ];
    for mode in [ExecutionMode::Guide, ExecutionMode::DryRun] {
        let io = Arc::new(Harness::default());
        let mut config = config();
        config.execution_mode = mode;
        let control = io.start_with_config(config).await;
        let replies = exchange(&control, &requests).await;
        for reply in &replies[..3] {
            let result = &reply["result"];
            let data = &result["structuredContent"];
            if mode == ExecutionMode::Guide {
                assert_eq!(result["isError"], true);
                assert_eq!(data["status"], "failed");
                assert!(data["reason"].as_str().unwrap().contains("Guide"));
            } else {
                assert_eq!(result["isError"], false);
                assert_eq!(data["status"], "planned");
                assert_eq!(data["executed"], false);
            }
        }
        assert_eq!(replies[3]["error"]["code"], -32602);
        assert_eq!(
            replies[4]["result"]["structuredContent"]["status"],
            "executed"
        );
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn mcp_delete_requires_local_review_no_tool_can_confirm_or_bypass_it() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[
            call(
                1,
                "desktop_act",
                json!({"action":{"key":{"chord":["Delete"]}}}),
            ),
            call(2, "session_resume", json!({})),
            call(3, "desktop_act", json!({"action":{"text":"oops"}})),
            call(4, "confirm_review", json!({"review_id":1})),
        ],
    )
    .await;
    let result = &replies[0]["result"]["structuredContent"];
    assert_eq!(result["status"], "reviewing");
    let review_id = result["review_id"].as_u64().unwrap();
    assert!(matches!(&io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Reviewing(prompt) if prompt.review_id == review_id));
    assert_blocked(&replies[1], "reviewing");
    assert_blocked(&replies[2], "reviewing");
    assert_eq!(replies[3]["error"]["code"], -32602);
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Reviewing
    );
    for key in ["Ctrl", "Enter"] {
        io.input.push(deskdive::desktop::InputEvent {
            server_time_ms: None,
            source: deskdive::desktop::InputSource::Synthetic,
            at: tokio::time::Instant::now(),
            kind: InputKind::Key {
                key: key.into(),
                pressed: true,
            },
        });
    }
    assert_eq!(control.status().await.unwrap().review_id, Some(review_id));
    assert!(io.applied.lock().unwrap().is_empty());
    let mut outcomes = control.review_outcomes();
    io.confirm(review_id);
    let (attempt, result) = outcomes.recv().await.unwrap();
    assert_eq!(attempt, review_id);
    result.unwrap();
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            3,
            Primitive::Key {
                chord: vec!["Delete".into()]
            }
        )]
    );
}

#[tokio::test]
async fn malformed_lines_do_not_corrupt_the_following_frame_or_execute_notifications() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = frames(&control, br#"{
{"jsonrpc":"2.0","id":true,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"unknown"}
{"jsonrpc":"2.0","method":"tools/call","params":{"name":"desktop_act","arguments":{"action":{"text":"silent"}}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_act","arguments":{"action":{"key":false}}}}
{"jsonrpc":"2.0","id":5,"method":"ping"}
"#).await;
    assert_eq!(replies.len(), 5);
    for (frame, code) in replies.iter().zip([-32700, -32600, -32601, -32602]) {
        assert_eq!(frame["error"]["code"], code);
    }
    assert!(replies[0]["id"].is_null());
    assert_eq!(replies[4]["id"], 5);
    assert!(replies[4]["result"].is_object());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn session_stop_on_the_same_pipe_preempts_an_unfinished_action() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};
    use tokio::time::timeout;

    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let (mut client, server) = duplex(4096);
    let (reader, writer) = tokio::io::split(server);
    let task = tokio::spawn(serve_rw(control.clone(), BufReader::new(reader), writer));
    let action = call(1, "desktop_act", json!({"action":{"text":"slow"}}));
    client
        .write_all(format!("{action}\n").as_bytes())
        .await
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let stop = call(2, "session_stop", json!({}));
    client
        .write_all(format!("{stop}\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(client).lines();
    let mut responses = Vec::new();
    for _ in 0..2 {
        let line = timeout(Duration::from_secs(1), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        responses.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    responses.sort_by_key(|r| r["id"].as_u64().unwrap());
    assert_blocked(&responses[0], "terminated");
    assert_eq!(
        responses[1]["result"]["structuredContent"]["state"],
        "terminated"
    );
    assert!(io.applied.lock().unwrap().is_empty());
    drop(lines);
    task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn pipelined_stop_does_not_wait_for_a_long_action_or_unblock_queued_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        exchange(
            &control,
            &[
                call(
                    1,
                    "desktop_act",
                    json!({"action":{"wait":{"secs":60,"nanos":0}}}),
                ),
                call(2, "desktop_act", json!({"action":{"text":"queued"}})),
                call(3, "session_stop", json!({})),
            ],
        ),
    )
    .await
    .unwrap();
    assert_eq!(replies.len(), 3);
    assert_blocked(&replies[0], "terminated");
    assert_blocked(&replies[1], "terminated");
    assert_eq!(
        replies[2]["result"]["structuredContent"]["state"],
        "terminated"
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn scoped_release_and_lookup_overtake_queued_requests_during_a_hold() {
    use deskdive::{
        control::{StepRef, start_control},
        models::routing::{RoutingConfig, build_models},
    };
    use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, duplex};
    use tokio::time::timeout;

    async fn send(writer: &mut (impl AsyncWrite + Unpin), requests: &[Value]) {
        writer.write_all(&request_lines(requests)).await.unwrap();
        writer.flush().await.unwrap();
    }
    async fn read(reader: &mut (impl AsyncBufRead + Unpin)) -> Value {
        let mut line = String::new();
        assert!(
            timeout(Duration::from_secs(3), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap()
                > 0
        );
        parse_frames(line.as_bytes()).remove(0)
    }

    for remote in [false, true] {
        let desktop = Arc::new(FakeDesktop::new());
        let control = start_control(
            deskdive::control::ControlConfig {
                max_hold_ms: 1000,
                ..config()
            },
            desktop.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            build_models(&RoutingConfig::default()).unwrap(),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (server, ipc) = ipc_peer(&control, dir.path());
        let listener = remote.then(|| spawn_ipc_server(ipc.endpoint(), server.clone()).unwrap());
        let (client, pipe) = duplex(8192);
        let (reader, writer) = tokio::io::split(pipe);
        let task = if remote {
            tokio::spawn(serve_rw_over_ipc(ipc, BufReader::new(reader), writer))
        } else {
            tokio::spawn(serve_rw(control.clone(), BufReader::new(reader), writer))
        };
        let (reader, mut writer) = tokio::io::split(client);
        let mut reader = BufReader::new(reader);

        send(&mut writer, &[call(1, "session_status", json!({}))]).await;
        let status = read(&mut reader).await;
        let caps = &status["result"]["structuredContent"]["host_capabilities"];
        assert_eq!(caps["surface"]["gestures"]["hold"], true);
        assert_eq!(caps["surface"]["max_hold_ms"], 1000);
        assert_eq!(caps["operations"]["release"], true);
        send(
            &mut writer,
            &[call(
                2,
                "desktop_act",
                json!({"action":{"begin_turn":{}},"request_id":"1"}),
            )],
        )
        .await;
        let begun = read(&mut reader).await;
        let turn_id = &begun["result"]["structuredContent"]["state"]["begun"]["turn_id"];
        assert!(turn_id.is_string(), "{begun}");
        send(&mut writer, &[call(3, "desktop_observe", json!({}))]).await;
        assert_eq!(
            read(&mut reader).await["result"]["content"][1]["mimeType"],
            "image/jpeg"
        );
        assert_eq!(control.status().await.unwrap().grant_owner, None);
        send(
            &mut writer,
            &[call(
                4,
                "desktop_act",
                json!({
                    "request_id":"2",
                    "action":{"hold":{"duration_ms":1000,"inputs":{"keys":{"keys":["a"]}}}}
                }),
            )],
        )
        .await;

        timeout(Duration::from_millis(750), async {
            while desktop.held_keys().is_empty() {
                tokio::task::yield_now().await;
            }
            assert_eq!(desktop.held_keys(), ["a"]);
            // An ordinary status request is already queued ahead of this lookup.
            send(
                &mut writer,
                &[
                    call(5, "session_status", json!({})),
                    call(6, "session_status", json!({"get_result":"2"})),
                ],
            )
            .await;
            let lookup = read(&mut reader).await;
            assert_eq!(lookup["id"], 6, "{lookup}");
            let step: StepRef = serde_json::from_value(
                lookup["result"]["structuredContent"]["state"]["in_flight"].clone(),
            )
            .unwrap();
            assert_eq!(json!(step.origin.turn_id.to_string()), *turn_id);
            let mut wrong = step.clone();
            wrong.proposal_id += 1;
            send(
                &mut writer,
                &[call(
                    7,
                    "desktop_act",
                    json!({
                        "request_id":"3","action":{"release":{"step":wrong}}
                    }),
                )],
            )
            .await;
            let refused = read(&mut reader).await;
            assert_eq!(refused["id"], 7);
            assert_eq!(
                refused["result"]["structuredContent"]["state"],
                json!({"refused":"stale_context"})
            );
            assert_eq!(desktop.held_keys(), ["a"]);
            assert_eq!(
                control.status().await.unwrap().grant_owner,
                Some(GrantOwner::Mcp)
            );
            send(
                &mut writer,
                &[call(
                    8,
                    "desktop_act",
                    json!({
                        "request_id":"4","action":{"release":{"step":step}}
                    }),
                )],
            )
            .await;
            let released = read(&mut reader).await;
            assert_eq!(released["id"], 8, "{released}");
            assert_eq!(
                released["result"]["structuredContent"]["state"],
                "completed"
            );
            let held = read(&mut reader).await;
            assert_eq!(held["id"], 4, "{held}");
            assert_eq!(held["result"]["structuredContent"]["status"], "executed");
            assert!(desktop.held_keys().is_empty());
            let queued = read(&mut reader).await;
            assert_eq!(queued["id"], 5, "{queued}");
            assert!(queued["result"]["structuredContent"]["grant_owner"].is_null());
        })
        .await
        .expect("scoped Release must settle before the 1000 ms Hold deadline");

        send(
            &mut writer,
            &[call(
                9,
                "desktop_act",
                json!({
                    "request_id":"5","action":{"finish":{"turn_id":turn_id}}
                }),
            )],
        )
        .await;
        assert_eq!(
            read(&mut reader).await["result"]["structuredContent"]["state"],
            "completed"
        );
        assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
        writer.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
        if let Some(listener) = listener {
            server.cancellation_token().cancel();
            listener.await.unwrap().unwrap();
        }
        control.stop().await.unwrap();
    }
}

#[tokio::test]
async fn observe_rejects_out_of_range_crops_with_display_bounds() {
    let io = Arc::new(Recorder::default());
    let desktop = Arc::new(FakeDesktop::new());
    let control = io.start_with(desktop, io.io.clone()).await;
    let replies = exchange(
        &control,
        &[
            call(
                1,
                "desktop_observe",
                json!({"monitor_id":"primary","roi":{"x":1279,"y":0,"width":2,"height":1}}),
            ),
            call(
                2,
                "desktop_observe",
                json!({"monitor_id":"primary","roi":{"x":-1,"y":0,"width":1,"height":1}}),
            ),
            call(
                3,
                "desktop_observe",
                json!({"monitor_id":"primary","roi":{"x":1,"y":0,"width":u32::MAX,"height":1}}),
            ),
            call(4, "desktop_observe", json!({"monitor_id":"absent"})),
        ],
    )
    .await;
    for reply in &replies[..3] {
        let error = &reply["error"];
        assert_eq!(error["code"], -32602);
        assert_eq!(
            error["data"]["bounds"],
            json!({"x":0,"y":0,"width":1280,"height":720})
        );
        assert_eq!(error["data"]["monitor_id"], "primary");
        assert!(error["message"].as_str().unwrap().contains("roi"));
    }
    assert_eq!(replies[3]["error"]["code"], -32602);
    assert!(
        replies[3]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("absent")
    );
}

#[tokio::test]
async fn invalid_capture_constraints_never_default_to_an_unscoped_screenshot() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let replies = exchange(
        &control,
        &[
            call(1, "desktop_observe", json!({"monitor":"secondary"})),
            call(2, "desktop_observe", json!({"max_size":[0,100]})),
            call(3, "desktop_observe", json!({"monitor_id":""})),
            call(
                4,
                "desktop_observe",
                json!({"roi":{"x":0,"y":1,"width":0,"height":2}}),
            ),
            call(5, "desktop_observe", json!({"roi":null})),
            call(6, "desktop_observe", json!({"since_observation_id":-1})),
        ],
    )
    .await;
    for reply in replies {
        assert_eq!(reply["error"]["code"], -32602);
    }
    assert!(!io.trace.lock().unwrap().contains(&"observe"));
}

#[tokio::test]
async fn invalid_roi_on_another_monitor_keeps_the_last_visible_action_frame() {
    let display = |id: &str, x| MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width: 160,
            height: 120,
        },
        scale_factor: 1.0,
        primary: x == 0,
        work_area: None,
    };
    let a = display("A", 0);
    let b = display("B", 160);
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![a, b.clone()]).unwrap());
    let io = Arc::new(Recorder::default());
    let handle = io.start_with(desktop.clone(), io.io.clone()).await;
    let replies = exchange(
        &handle,
        &[
            call(1, "desktop_observe", json!({"monitor_id":"A"})),
            call(
                2,
                "desktop_observe",
                json!({"monitor_id":"B","roi":{"x":159,"y":0,"width":10,"height":10}}),
            ),
            call(3, "session_status", json!({})),
            call(4, "desktop_act", json!({"action":{"text":"seen"}})),
        ],
    )
    .await;
    let shown: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let id = &shown["observation_id"];
    assert_eq!(
        replies[1]["error"],
        json!({
            "code":-32602, "message":"roi must fit inside the display bounds in virtual desktop pixels",
            "data":{"monitor_id":"B", "bounds":b.bounds}
        })
    );
    assert_eq!(
        &replies[2]["result"]["structuredContent"]["observation_id"],
        id
    );
    let receipt = &replies[3]["result"]["structuredContent"];
    assert_eq!(receipt["status"], "executed");
    assert_eq!(&receipt["observation_id"], id);
    assert_eq!(desktop.recorded(), vec![Primitive::Text("seen".into())]);
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_observation_preserves_monitor_window_and_pointer_geometry() {
    use deskdive::{
        config::AppConfig,
        daemon::{DaemonServer, LocalIpcClient, spawn_ipc_server},
        desktop::WindowInfo,
        mcp::serve_rw_over_ipc,
        telemetry::JsonlLedger,
    };
    let display = |id: &str, x| MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width: 100,
            height: 100,
        },
        scale_factor: 1.5,
        primary: x == 0,
        work_area: None,
    };
    let monitors = vec![display("left", -100), display("main", 0)];
    let desktop = Arc::new(FakeDesktop::with_monitors(monitors.clone()).unwrap());
    let window = WindowInfo {
        id: "w1".into(),
        title: "Notes".into(),
        app: Some("Editor".into()),
        editable: Some(true),
        bounds: Some(monitors[0].bounds),
    };
    desktop.set_active_window(Some(window.clone()));
    desktop.inject_physical(InputKind::Motion { dx: 199., dy: 99. });
    let io = Arc::new(Recorder::default());
    let control = io.start_with(desktop, io.io.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new(
        control,
        Arc::new(deskdive::overlay::FakeOverlay::new()),
        dir.path().join("app.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("logs")).unwrap(),
    )
    .unwrap();
    let socket = dir.path().join("run/mcp.sock");
    let task = spawn_ipc_server(&socket, server.clone()).unwrap();
    let line = format!(
        "{}\n{}\n{}\n",
        call(1, "desktop_observe", json!({})),
        call(2, "desktop_observe", json!({"since_observation_id":1})),
        call(3, "desktop_observe", json!({"since_observation_id":2})),
    );
    let mut out = vec![];
    serve_rw_over_ipc(
        Arc::new(LocalIpcClient::new(socket)),
        line.as_bytes(),
        &mut out,
    )
    .await
    .unwrap();
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
    let replies: Vec<Value> = serde_json::Deserializer::from_slice(&out)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(replies.len(), 3);
    for (id, reply) in [(2, &replies[1]), (3, &replies[2])] {
        let result = &reply["result"];
        assert_eq!(result["structuredContent"]["status"], "unchanged");
        assert_eq!(
            result["structuredContent"]["envelope"]["observation_id"],
            id
        );
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
    }
    assert_eq!(
        server.host().jpeg_encodes(),
        1,
        "only the initial image needs JPEG"
    );
    let reply = &replies[0];
    let geometry: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(geometry["monitors"], json!(monitors));
    assert_eq!(geometry["active_window"], json!(window));
    assert_eq!(
        geometry["pointer"],
        json!({"point":{"x":1.0,"y":1.0},"left":false,"right":false,"scroll":0})
    );
}

#[cfg(unix)]
#[tokio::test]
async fn guide_can_draw_but_review_rejects_canvas_changes_on_both_transports() {
    use deskdive::{
        config::AppConfig,
        daemon::{DaemonServer, LocalIpcClient, spawn_ipc_server},
        mcp::serve_rw_over_ipc,
        overlay::FakeOverlay,
        telemetry::JsonlLedger,
    };
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::Guide;
        app.control.action_block_enabled = true;
        let control = io.start_with_config((&app).into()).await;
        let dir = tempfile::tempdir().unwrap();
        let server = DaemonServer::new(
            control.clone(),
            Arc::new(FakeOverlay::new()),
            dir.path().join("app.toml"),
            &app,
            JsonlLedger::new(dir.path().join("logs")).unwrap(),
        )
        .unwrap();
        let socket = dir.path().join("run/mcp.sock");
        let task = remote.then(|| spawn_ipc_server(&socket, server.clone()).unwrap());
        let request = |rpc: Value| {
            let control = control.clone();
            let client = Arc::new(LocalIpcClient::new(&socket));
            async move {
                if !remote {
                    return exchange(&control, &[rpc]).await.remove(0);
                }
                let line = format!("{rpc}\n");
                let mut out = vec![];
                serve_rw_over_ipc(client, line.as_bytes(), &mut out)
                    .await
                    .unwrap();
                serde_json::from_slice(&out).unwrap()
            }
        };
        let annotation = call(
            1,
            "overlay_annotate",
            json!({"shapes":[{"circle":{"center":{"x":0.2,"y":0.4},"radius_px":8.0}}]}),
        );
        let draw = request(annotation.clone()).await;
        assert_eq!(draw["result"]["structuredContent"]["status"], "executed");
        assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
        control
            .set_execution_mode(ExecutionMode::DryRun)
            .await
            .unwrap();
        let plan=request(call(2,"desktop_act",json!({"update":{"block":[{"type_text":{"text":"first"}},{"type_text":{"text":"next"}}]}}))).await;
        assert_eq!(
            plan["result"]["structuredContent"]["outcome"],
            json!({"status":"planned","planned_steps":2})
        );
        assert_eq!(plan["result"]["structuredContent"]["executed"], false);
        control
            .set_execution_mode(ExecutionMode::StepConfirm)
            .await
            .unwrap();
        let held = request(call(3, "desktop_act", json!({"action":{"text":"review"}}))).await;
        assert_eq!(held["result"]["structuredContent"]["status"], "reviewing");
        let id = io.last_review().review_id;
        assert_blocked(&request(annotation).await, "reviewing");
        assert_eq!(io.last_review().review_id, id);
        assert!(io.applied.lock().unwrap().is_empty());
        if let Some(task) = task {
            server.cancellation_token().cancel();
            task.await.unwrap().unwrap();
        } else {
            control.stop().await.unwrap();
        }
    }
}

#[tokio::test]
async fn headless_overlay_refuses_confirmation_gated_actions_without_entering_reviewing() {
    use deskdive::{
        config::AppConfig,
        daemon::{DaemonServer, LocalIpcClient, spawn_ipc_server},
        mcp::serve_rw_over_ipc,
        overlay::Overlay,
        telemetry::JsonlLedger,
    };
    let mut refusals = Vec::new();
    for remote in [false, true] {
        let io = Arc::new(Harness::default());
        let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
        let control = io.start_with_overlay(config(), overlay.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let server = DaemonServer::new(
            control.clone(),
            overlay,
            dir.path().join("app.toml"),
            &AppConfig::default(),
            JsonlLedger::new(dir.path().join("logs")).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("run/mcp.sock");
        #[cfg(windows)]
        let endpoint =
            std::path::PathBuf::from(format!(r"\\.\pipe\deskdive-test-{}", uuid::Uuid::new_v4()));
        let task = remote.then(|| spawn_ipc_server(&endpoint, server.clone()).unwrap());
        let request = |rpc: Value| {
            let control = control.clone();
            let client = Arc::new(LocalIpcClient::new(&endpoint));
            async move {
                if !remote {
                    return exchange(&control, &[rpc]).await.remove(0);
                }
                let line = format!("{rpc}\n");
                let mut out = vec![];
                serve_rw_over_ipc(client, line.as_bytes(), &mut out)
                    .await
                    .unwrap();
                serde_json::from_slice(&out).unwrap()
            }
        };
        let refused = tokio::time::timeout(
            Duration::from_secs(1),
            request(call(
                1,
                "desktop_act",
                json!({"action":{"key":{"chord":["Delete"]}}}),
            )),
        )
        .await
        .expect("confirmation_unavailable must be immediate");
        let refused = &refused["result"];
        assert_eq!(refused["isError"], true);
        assert_eq!(refused["structuredContent"]["status"], "failed");
        assert_eq!(
            refused["structuredContent"]["reason"],
            ERR_REVIEW_UNAVAILABLE
        );
        refusals.push(refused["structuredContent"].clone());
        let status = request(call(2, "session_status", json!({}))).await;
        let status = &status["result"]["structuredContent"];
        assert_eq!(status["state"], "ready");
        assert!(status["review_id"].is_null());
        assert!(status["grant_owner"].is_null());
        assert_eq!(status["host_capabilities"]["confirmation"], false);
        assert!(io.applied.lock().unwrap().is_empty());
        let safe = request(call(3, "desktop_act", json!({"action":{"text":"safe"}}))).await;
        assert_eq!(safe["result"]["structuredContent"]["status"], "executed");
        assert_eq!(
            *io.applied.lock().unwrap(),
            [(1, Primitive::Text("safe".into()))]
        );
        // Correlated requests must expose the same immediate refusal after
        // observing, without a pending review or another desktop effect.
        let requests = [
            call(4, "desktop_observe", json!({})),
            call(
                5,
                "desktop_act",
                json!({"request_id":"1","action":{"key":{"chord":["Delete"]}}}),
            ),
            call(6, "session_status", json!({})),
        ];
        let scoped = tokio::time::timeout(Duration::from_secs(1), async {
            if remote {
                ipc_exchange(Arc::new(LocalIpcClient::new(&endpoint)), &requests).await
            } else {
                exchange(&control, &requests).await
            }
        })
        .await
        .expect("correlated confirmation refusal must be immediate");
        assert_eq!(scoped[1]["result"]["isError"], true, "{}", scoped[1]);
        refusals.push(scoped[1]["result"]["structuredContent"].clone());
        let status = &scoped[2]["result"]["structuredContent"];
        assert_eq!(status["state"], "ready");
        assert!(status["review_id"].is_null());
        assert!(status["grant_owner"].is_null());
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        if let Some(task) = task {
            server.cancellation_token().cancel();
            task.await.unwrap().unwrap();
        } else {
            control.stop().await.unwrap();
        }
    }
    let fields: Vec<_> = refusals
        .iter()
        .map(|data| {
            json!({
                "status":data["status"],
                "code":data["code"],
                "review_required":data["review_required"],
                "executed":data["executed"],
                "retryable":data["retryable"]
            })
        })
        .collect();
    assert_eq!(
        fields,
        vec![
            json!({
                "status":"failed",
                "code":"confirmation_unavailable",
                "review_required":true,
                "executed":false,
                "retryable":false
            });
            4
        ],
        "local/IPC legacy and correlated refusal payloads: {refusals:?}"
    );
}

#[tokio::test]
async fn pointer_actions_map_a_point_in_the_observed_monitor_frame() {
    use deskdive::desktop::{CaptureRequest, DesktopBackend};
    // Issue #106: a primary monitor narrower than the virtual desktop.
    let display = |id: &str, x, width| MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width,
            height: 100,
        },
        scale_factor: 1.0,
        primary: x == 0,
        work_area: None,
    };
    let desktop = Arc::new(
        FakeDesktop::with_monitors(vec![display("A", 0, 200), display("B", 200, 300)]).unwrap(),
    );
    let io = Arc::new(Recorder::default());
    let control = io.start_with(desktop.clone(), io.io.clone()).await;
    let pointer = || async {
        let whole = desktop.observe(CaptureRequest::default()).await.unwrap();
        let point = whole.pointer.expect("pointer on the desktop").point;
        point.to_pixel(whole.bounds).unwrap()
    };
    let target = json!({"point":{"x":0.5,"y":0.5}});
    let observed = exchange(
        &control,
        &[call(1, "desktop_observe", json!({"monitor_id":"A"}))],
    )
    .await;
    assert!(observed[0]["result"].is_object(), "{observed:?}");
    let moved = exchange(
        &control,
        &[call(
            2,
            "desktop_act",
            json!({"action":{"move":{"target":target}}}),
        )],
    )
    .await;
    assert_eq!(
        moved[0]["result"]["structuredContent"]["status"], "executed",
        "{moved:?}"
    );
    let after_move = pointer().await;
    exchange(
        &control,
        &[call(3, "desktop_observe", json!({"monitor_id":"A"}))],
    )
    .await;
    let clicked = exchange(
        &control,
        &[call(
            4,
            "desktop_act",
            json!({"action":{"click":{"target":target,"button":"left","count":1}}}),
        )],
    )
    .await;
    let status = &clicked[0]["result"]["structuredContent"]["status"];
    assert!(status == "executed" || status == "verified", "{clicked:?}");
    let after_click = pointer().await;
    assert_eq!(after_click, (100, 50), "click maps on monitor A");
    assert_eq!(after_move, after_click, "move and click map the same point");
}

#[tokio::test]
async fn mcp_rejects_return_observation_after_cropped_observe_until_full_observe() {
    for remote in [false, true] {
        for correlated in [false, true] {
            let io = Arc::new(Harness::default());
            let control = io.start().await;
            let roi = json!({"x":0,"y":10,"width":40,"height":20});
            let movement = |id| {
                let mut args = json!({
                    "action":{"move":{"target":{"point":{"x":0.25,"y":0.5}}}},
                    "return_observation":true
                });
                if correlated {
                    args["request_id"] = json!("1");
                }
                call(id, "desktop_act", args)
            };
            let replies = exchange_on(
                &control,
                remote,
                &[
                    call(1, "desktop_observe", json!({"roi":roi})),
                    movement(2),
                    call(
                        3,
                        "desktop_observe",
                        json!({"roi":roi,"since_observation_id":1}),
                    ),
                    movement(4),
                    call(5, "desktop_observe", json!({"include_image":true})),
                    movement(6),
                ],
            )
            .await;
            assert_eq!(
                replies[0]["result"]["content"][1]["mimeType"], "image/jpeg",
                "{}",
                replies[0]
            );
            assert_eq!(
                replies[2]["result"]["structuredContent"]["status"],
                "unchanged"
            );
            for reply in [&replies[1], &replies[3]] {
                assert_eq!(
                    reply["error"],
                    json!({
                        "code": -32602,
                        "message": "After a crop, omit return_observation and use desktop_observe with roi.",
                    })
                );
            }
            assert_eq!(replies[4]["result"]["content"][1]["mimeType"], "image/jpeg");
            assert_eq!(
                replies[5]["result"]["content"][1]["mimeType"], "image/jpeg",
                "{}",
                replies[5]
            );
            let meta: Value =
                serde_json::from_str(replies[5]["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(meta["status"], "executed");
            assert_eq!(meta["observation"]["observation_id"], 4);
            assert_eq!(meta["observation"]["width"], 64);
            assert_eq!(meta["observation"]["height"], 48);
            assert_eq!(io.applied.lock().unwrap().len(), 1);
            assert_eq!(io.captures.load(Ordering::Relaxed), 4);
            control.stop().await.unwrap();
        }
    }
}

#[tokio::test]
async fn guide_mcp_keeps_annotations_on_the_drawn_monitor() {
    use deskdive::overlay::{AnnotationLifecycle, AnnotationOwner, OverlayShape};
    let display = |id: &str, x, y, width, height| MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y,
            width,
            height,
        },
        scale_factor: 1.0,
        primary: x == 0,
        work_area: None,
    };
    for remote in [false, true] {
        for correlated in [false, true] {
            let left = display("left", -1920, 237, 1920, 1200);
            let main = display("main", 0, 0, 2560, 1440);
            let desktop =
                Arc::new(FakeDesktop::with_monitors(vec![left.clone(), main.clone()]).unwrap());
            let io = Arc::new(Recorder::default());
            let control = io.start_with(desktop.clone(), io.io.clone()).await;
            control
                .set_execution_mode(ExecutionMode::Guide)
                .await
                .unwrap();
            // Consecutive grant IDs detect even a briefly acquired and released Grant.
            let grant = control
                .acquire_grant(GrantOwner::Cli, None)
                .await
                .unwrap()
                .unwrap();
            control.release_grant(grant.id).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let (server, ipc) = ipc_peer(&control, dir.path());
            let listener =
                remote.then(|| spawn_ipc_server(ipc.endpoint(), server.clone()).unwrap());
            let host: Box<dyn Host> = if remote {
                Box::new(IpcHost::new(ipc.clone()))
            } else {
                Box::new(LocalHost::new(control.clone()))
            };
            let dispatcher = Dispatcher::new(host.as_ref());
            let requests = async |requests: &[Value]| {
                if correlated {
                    let mut replies = Vec::new();
                    for request in requests {
                        replies.push(dispatcher.dispatch(request.clone()).await.unwrap());
                    }
                    replies
                } else if remote {
                    ipc_exchange(ipc.clone(), requests).await
                } else {
                    exchange(&control, requests).await
                }
            };
            let owner = if correlated {
                let replies = requests(&[call(1, "session_status", json!({}))]).await;
                AnnotationOwner::Client(serde_json::from_value(
                    replies[0]["result"]["structuredContent"]["host_capabilities"]["client_scope"].clone(),
                ).unwrap())
            } else {
                AnnotationOwner::Session
            };
            let begin = async |id: i64, request_id: &str| {
                let replies = requests(&[call(
                    id,
                    "desktop_act",
                    json!({
                        "request_id":request_id, "action":{"begin_turn":{}}
                    }),
                )])
                .await;
                let turn =
                    replies[0]["result"]["structuredContent"]["state"]["begun"]["turn_id"].clone();
                assert!(turn.is_string(), "{replies:?}");
                turn
            };
            let finish = async |id: i64, request_id: &str, turn: Value| {
                let replies = requests(&[call(
                    id,
                    "desktop_act",
                    json!({
                        "request_id":request_id,"action":{"finish":{"turn_id":turn}}
                    }),
                )])
                .await;
                assert_eq!(
                    replies[0]["result"]["structuredContent"]["state"],
                    "completed"
                );
            };
            let first_turn = if correlated {
                Some(begin(2, "1").await)
            } else {
                None
            };
            let draw = |id, request_id, rectangle| {
                let mut args =
                    json!({"shapes":[{"circle":{"center":{"x":0.5,"y":0.5},"radius_px":12.0}}]});
                if correlated {
                    args["request_id"] = json!(request_id);
                }
                if rectangle {
                    args["shapes"].as_array_mut().unwrap().push(json!({
                        "normalized_rect":{"top_left":{"x":0.0,"y":0.0},"bottom_right":{"x":1.0,"y":1.0}}
                    }));
                }
                call(id, "overlay_annotate", args)
            };
            let centers = || {
                let (scene, _) = io.last();
                scene
                    .shapes
                    .iter()
                    .filter_map(|shape| match shape {
                        OverlayShape::Circle { center, .. } => {
                            Some(center.to_pixel(scene.bounds).unwrap())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let replies = requests(&[
                call(3, "desktop_observe", json!({"monitor_id":"left"})),
                draw(4, "2", false),
            ])
            .await;
            assert_eq!(
                replies[1]["result"]["structuredContent"]["status"], "executed",
                "{}",
                replies[1]
            );
            if let Some(turn) = first_turn {
                finish(5, "3", turn).await;
            }
            let meta: Value =
                serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            let viewport: ObservationViewport =
                serde_json::from_value(meta["viewport"].clone()).unwrap();
            let (scene, context) = io.last();
            assert_eq!(scene.bounds, left.bounds, "settled scene");
            assert_eq!(scene.pill, PillState::Ready);
            let layer = context.annotations.unwrap();
            assert_eq!(layer.owner, owner);
            assert_eq!(layer.source_bounds, left.bounds);
            assert_eq!(layer.source_observation, Some(viewport.source));
            assert_eq!(layer.topology_revision, Some(viewport.topology_revision));
            assert_eq!(layer.lifecycle, AnnotationLifecycle::UntilCleared);
            let before_motion = control.status().await.unwrap();
            assert_eq!(before_motion.grant_owner, None);
            desktop.inject_physical(InputKind::Motion { dx: 40.0, dy: 20.0 });
            let observed =
                requests(&[call(6, "desktop_observe", json!({"monitor_id":"main"}))]).await;
            assert_eq!(
                observed[0]["result"]["content"][1]["mimeType"],
                "image/jpeg"
            );
            control.set_muted(true).await.unwrap();
            assert_eq!(io.last().1.annotations.unwrap(), layer);
            assert_eq!(centers(), [(-960, 837)]);
            let after_motion = control.status().await.unwrap();
            assert_eq!(after_motion.execution_epoch, before_motion.execution_epoch);
            assert_eq!(after_motion.state, SessionState::Ready);

            let second_turn = if correlated {
                Some(begin(7, "4").await)
            } else {
                None
            };
            let drawn = requests(&[draw(8, "5", correlated)]).await;
            assert_eq!(
                drawn[0]["result"]["structuredContent"]["status"], "executed",
                "{}",
                drawn[0]
            );
            if let Some(turn) = second_turn {
                finish(9, "6", turn).await;
            }
            assert_eq!(centers(), [(-960, 837), (1280, 720)]);
            let (scene, context) = io.last();
            let appended = context.annotations.unwrap();
            assert_eq!(appended.owner, owner);
            assert_eq!(appended.topology_revision, layer.topology_revision);
            assert_eq!(appended.shapes, scene.shapes);
            if correlated {
                assert_eq!(appended.shapes.len(), 3);
                assert_eq!(
                    appended.shapes[2],
                    OverlayShape::Box {
                        bounds: main.bounds
                    }
                );
            } else {
                assert_eq!(appended.shapes.len(), 2);
            }
            assert!(desktop.recorded().is_empty());
            assert_eq!(control.status().await.unwrap().grant_owner, None);
            let next = control
                .acquire_grant(GrantOwner::Cli, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                next.id.0,
                grant.id.0 + 1,
                "Guide must never acquire an execution Grant"
            );
            control.release_grant(next.id).await.unwrap();
            dispatcher.retire().await;
            if let Some(listener) = listener {
                server.cancellation_token().cancel();
                listener.await.unwrap().unwrap();
            }
            control.stop().await.unwrap();
        }
    }
}

type StandalonePipe = (
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
    tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    tokio::task::JoinHandle<Result<(), deskdive::mcp::McpError>>,
);

fn spawn_standalone_pipe(control: ControlHandle) -> StandalonePipe {
    use deskdive::mcp::serve_rw_standalone;
    use tokio::io::{AsyncBufReadExt, BufReader, duplex};

    let (client, server_io) = duplex(4096);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, cli_w) = tokio::io::split(client);
    let mcp = tokio::spawn(serve_rw_standalone(control, BufReader::new(srv_r), srv_w));
    (cli_w, BufReader::new(cli_r).lines(), mcp)
}

async fn send_rpc(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, req: Value) {
    use tokio::io::AsyncWriteExt;
    writer
        .write_all(format!("{req}\n").as_bytes())
        .await
        .unwrap();
}

async fn recv_rpc(
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    >,
) -> Value {
    let line = tokio::time::timeout(std::time::Duration::from_secs(2), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .expect("expected complete JSON-RPC reply before standalone exit");
    serde_json::from_str(&line).unwrap()
}

fn claimed_server(
    dir: &std::path::Path,
    control: ControlHandle,
) -> (std::path::PathBuf, DaemonServer) {
    use deskdive::control::{ClaimError, DesktopClaim};
    let run_dir = dir.join("run");
    let claim = DesktopClaim::try_acquire(&run_dir).unwrap();
    let server = DaemonServer::new_with_options(
        control,
        Arc::new(FakeOverlay::new()),
        dir.join("app.toml"),
        &AppConfig::default(),
        Arc::new(JsonlLedger::new(dir.join("logs")).unwrap()),
        None,
        None,
        Some(claim),
        None,
    )
    .unwrap();
    assert!(matches!(
        DesktopClaim::try_acquire(&run_dir),
        Err(ClaimError::Busy(_))
    ));
    (run_dir, server)
}

#[tokio::test]
async fn standalone_mcp_flushes_session_stop_reply_and_releases_runtime_lock_without_eof() {
    use deskdive::control::DesktopClaim;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let control = Arc::new(Harness::default()).start().await;
    let (run_dir, server) = claimed_server(dir.path(), control);
    let panel = server.run_background();
    let cancel = server.cancellation_token();
    let (mut cli_w, mut lines, mcp) = spawn_standalone_pipe(server.control().clone());

    // Keep stdin open (no EOF) across session_stop.
    send_rpc(&mut cli_w, call(1, "session_stop", json!({}))).await;
    let reply = recv_rpc(&mut lines).await;
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["structuredContent"]["state"], "terminated");

    tokio::time::timeout(Duration::from_secs(2), mcp)
        .await
        .expect("standalone MCP must exit promptly without waiting for stdin EOF")
        .unwrap()
        .unwrap();

    // Mirror main.rs teardown after serve_stdio returns.
    cancel.cancel();
    panel.await.unwrap();
    drop(server);

    DesktopClaim::try_acquire(&run_dir)
        .expect("runtime.lock must be released once standalone MCP exits");
    drop((cli_w, lines));
}

#[tokio::test]
async fn standalone_mcp_exits_and_releases_runtime_lock_on_external_hud_stop_while_idle() {
    use deskdive::{control::DesktopClaim, overlay::OverlayEvent};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(Harness::default());
    let (run_dir, server) = claimed_server(dir.path(), io.start().await);
    let panel = server.run_background();
    let cancel = server.cancellation_token();
    let (mut cli_w, mut lines, mcp) = spawn_standalone_pipe(server.control().clone());

    send_rpc(&mut cli_w, call(1, "session_status", json!({}))).await;
    assert_eq!(
        recv_rpc(&mut lines).await["result"]["structuredContent"]["state"],
        "ready"
    );

    // Simulate clicking HUD Stop while stdin stays idle and open (no EOF).
    io.hud.push(OverlayEvent::StopClicked);

    tokio::time::timeout(Duration::from_secs(2), mcp)
        .await
        .expect("standalone MCP must exit on HUD Stop without waiting for stdin EOF")
        .unwrap()
        .unwrap();

    cancel.cancel();
    panel.await.unwrap();
    drop(server);

    DesktopClaim::try_acquire(&run_dir)
        .expect("runtime.lock must be released after external HUD Stop");
    drop((cli_w, lines));
}

#[tokio::test]
async fn standalone_mcp_flushes_in_flight_and_pipelined_replies_before_exiting_on_stop() {
    use deskdive::overlay::OverlayEvent;
    use std::time::Duration;

    for external_stop in [true, false] {
        let io = Arc::new(Harness::default());
        let (mut cli_w, mut lines, mcp) = spawn_standalone_pipe(io.start().await);
        send_rpc(
            &mut cli_w,
            call(1, "desktop_act", json!({"action":{"text":"slow"}})),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !io.trace.lock().unwrap().contains(&"holding") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        if external_stop {
            io.hud.push(OverlayEvent::StopClicked);
        } else {
            send_rpc(&mut cli_w, call(2, "session_stop", json!({}))).await;
        }

        let first = recv_rpc(&mut lines).await;
        assert_eq!(first["id"], 1);
        assert_blocked(&first, "terminated");
        if !external_stop {
            let second = recv_rpc(&mut lines).await;
            assert_eq!(second["id"], 2);
            assert_eq!(second["result"]["structuredContent"]["state"], "terminated");
        }

        tokio::time::timeout(Duration::from_secs(2), mcp)
            .await
            .expect("standalone MCP must exit after flushing pending replies")
            .unwrap()
            .unwrap();
        drop((cli_w, lines));
    }
}

#[tokio::test]
async fn standalone_mcp_stays_alive_on_pause_until_stop_or_eof() {
    use std::time::Duration;

    let control = Arc::new(Harness::default()).start().await;
    let (mut cli_w, mut lines, mcp) = spawn_standalone_pipe(control.clone());

    control.pause().await.unwrap();
    send_rpc(&mut cli_w, call(1, "session_status", json!({}))).await;
    assert_eq!(
        recv_rpc(&mut lines).await["result"]["structuredContent"]["state"],
        "paused"
    );
    assert!(!mcp.is_finished());

    control.resume().await.unwrap();
    send_rpc(
        &mut cli_w,
        call(2, "desktop_act", json!({"action":{"text":"resumed"}})),
    )
    .await;
    assert_eq!(
        recv_rpc(&mut lines).await["result"]["structuredContent"]["status"],
        "executed"
    );

    control.stop().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), mcp)
        .await
        .expect("standalone MCP must exit on Stop after staying alive through Pause/Resume")
        .unwrap()
        .unwrap();
    drop((cli_w, lines));
}
