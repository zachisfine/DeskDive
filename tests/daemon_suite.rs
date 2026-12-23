use deskdive::daemon::*;
#[tokio::test]
async fn a_late_release_cannot_displace_the_controller_after_pause_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let control = server.control();
    let first = control
        .acquire_grant(GrantOwner::Voice, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    assert_eq!(
        server.request(IpcRequest::Resume).await,
        IpcResponse::Accepted
    );
    let second = control
        .acquire_grant(GrantOwner::Tui, None)
        .await
        .unwrap()
        .unwrap();
    control.release_grant(first.id).await.unwrap();
    let action = IpcRequest::Submit {
        envelope: support::envelope(&control.status().await.unwrap()),
        owner: Some(GrantOwner::Mcp),
        update: deskdive::control::Update::Ready(deskdive::control::Action::Text("draft".into())),
    };
    assert_eq!(
        server.request(action.clone()).await,
        IpcResponse::Busy {
            owner: GrantOwner::Tui
        }
    );
    control.release_grant(second.id).await.unwrap();
    assert!(matches!(
        server.request(action).await,
        IpcResponse::Submitted(deskdive::host::SubmissionOutcome::Applied { .. })
    ));
}

// Keep process-global home changes out of the test runner and its other tests.
fn isolated_home(name: &str) -> bool {
    if std::env::var("DESKDIVE_HOME_TEST").as_deref() == Ok(name) {
        return true;
    }
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1", "-q"])
        .env("DESKDIVE_HOME_TEST", name)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    false
}

mod uplink_tests {
    #[cfg(unix)]
    pub(super) mod wire {
        use super::*;
        use deskdive::{
            control::CommandOutcome,
            daemon::{AgentPermissionDecision as Decision, JobRef, UplinkAdaptor, UplinkEvent},
        };
        use std::{sync::Arc, time::Duration};

        pub(crate) fn agent(
            kind: UplinkKind,
            script: &str,
        ) -> (tempfile::TempDir, Arc<dyn UplinkAdaptor>) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("stdio fixture.py");
            let prelude = r#"
import json
def read(): return json.loads(input())
def send(**frame): print(json.dumps(frame), flush=True)
def rpc(**frame): send(jsonrpc="2.0", **frame)
"#;
            std::fs::write(&path, format!("{prelude}{script}")).unwrap();
            let agent = from_config(&UplinkConfig {
                enabled: true,
                kind,
                executable: "python3".into(),
                argv: vec![path.to_str().unwrap().into()],
            })
            .unwrap();
            (dir, agent)
        }

        async fn next(agent: &Arc<dyn UplinkAdaptor>) -> UplinkEvent {
            tokio::time::timeout(Duration::from_secs(3), agent.next_event())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        }

        #[tokio::test]
        async fn local_task_stream_filters_jobs_and_fails_on_eof() {
            let (_dir, agent) = agent(
                UplinkKind::LocalStream,
                r#"
req=read()
assert req["type"]=="prompt"
job=req["job_ref"]
if req["text"]=="crash": raise SystemExit
send(type="finished",job_ref="other",outcome="completed")
send(type="progress",job_ref=job,message=req["text"])
assert read()=={"type":"steer","job_ref":job,"text":"more"}
send(type="finished",job_ref=job,outcome="planned")
"#,
            );
            assert!(!agent.capabilities().permissions);
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "go".into()
                }
            );
            agent.steer(job, "more".into()).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Planned
                }
            );
            let another = agent.prompt("crash".into()).await.unwrap().job_ref;
            assert_ne!(another, job);
            assert!(agent.cancel_job(job).await.is_err());
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: another,
                    outcome: CommandOutcome::Failed
                }
            );
        }

        #[tokio::test]
        async fn codex_steers_the_active_turn_and_ignores_other_turns() {
            let preset = deskdive::daemon::local_stream::codex_app_server();
            assert_eq!(preset.argv, ["app-server"]);
            assert!(!preset.enabled);
            let (_dir, agent) = agent(
                preset.kind,
                r#"
def accept(method, result):
    req=read()
    assert req["method"]==method
    send(id=req["id"],result=result)
    return req["params"]
accept("initialize",{})
assert read()["method"]=="initialized"
accept("thread/start",{"thread":{"id":"thread"}})
start=accept("turn/start",{"turn":{"id":"current"}})
assert start["threadId"]=="thread" and start["input"][0]["text"]=="go"
send(method="turn/completed",params={"threadId":"thread","turn":{"id":"other","status":"failed"}})
send(method="item/agentMessage/delta",params={"threadId":"thread","turnId":"current","delta":"hello"})
params=accept("turn/steer",{"turnId":"current"})
assert params["expectedTurnId"]=="current" and params["input"][0]["text"]=="more"
send(method="turn/completed",params={"threadId":"thread","turn":{"id":"current","status":"completed"}})
"#,
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "hello".into()
                }
            );
            agent.steer(job, "more".into()).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Completed
                }
            );
        }

        #[tokio::test]
        async fn cancellation_is_scoped_and_closes_the_pending_permission() {
            let (dir, agent) = agent(
                UplinkKind::Acp,
                &format!(
                    "{ACP}{}",
                    r#"
import pathlib
assert read()=={"method":"session/cancel","jsonrpc":"2.0","params":{"sessionId":"s"}}
assert read()=={"jsonrpc":"2.0","id":82,"result":{"outcome":{"outcome":"cancelled"}}}
pathlib.Path(__file__).with_name("cancelled").touch()
"#
                ),
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert!(matches!(next(&agent).await, UplinkEvent::Progress { .. }));
            let UplinkEvent::Permission(req) = next(&agent).await else {
                panic!("expected permission")
            };
            assert!(
                agent
                    .cancel_job(JobRef(uuid::Uuid::new_v4()))
                    .await
                    .is_err()
            );
            agent.cancel_job(job).await.unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Cancelled
                }
            );
            assert!(dir.path().join("cancelled").exists());
            assert!(
                agent
                    .decide_permission(job, req.request_id, Decision::Cancelled)
                    .await
                    .is_err()
            );
        }

        pub(crate) const ACP: &str = r#"
req=read()
assert req["method"]=="initialize" and req["params"]["protocolVersion"]==1
rpc(id=req["id"],result={"protocolVersion":1,"agentCapabilities":{}})
req=read()
assert req["method"]=="session/new" and req["params"]["mcpServers"]==[]
rpc(id=req["id"],result={"sessionId":"s"})
req=read()
assert req["method"]=="session/prompt" and req["params"]["sessionId"]=="s"
rpc(method="session/update",params={"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}})
def ask():
    rpc(id=82,method="session/request_permission",params={"sessionId":"s","toolCall":{"title":"Build","toolCallId":"t"},"options":[{"kind":"allow_always","optionId":"all"},{"kind":"allow_once","optionId":"once"},{"kind":"reject_once","optionId":"deny"}]})
ask()
"#;

        #[tokio::test]
        async fn acp_serializes_steering_and_only_replies_to_current_offers() {
            let (_dir, agent) = agent(
                UplinkKind::Acp,
                &format!(
                    "{ACP}{}",
                    r#"
assert read()=={"jsonrpc":"2.0","id":82,"result":{"outcome":{"outcome":"selected","optionId":"once"}}}
rpc(id=req["id"],result={"stopReason":"end_turn"})
again=read()
assert again["id"]!=req["id"] and again["method"]=="session/prompt" and again["params"]["prompt"][0]["text"]=="more"
ask()
assert read()["result"]["outcome"]=={"outcome":"selected","optionId":"deny"}
rpc(id=again["id"],result={"stopReason":"end_turn"})
"#
                ),
            );
            let job = agent.prompt("go".into()).await.unwrap().job_ref;
            assert!(agent.prompt("busy".into()).await.is_err());
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Progress {
                    job_ref: job,
                    message: "working".into()
                }
            );
            let UplinkEvent::Permission(req) = next(&agent).await else {
                panic!("expected permission")
            };
            assert_eq!(req.job_ref, job);
            assert_eq!(req.title, "Build");
            agent.steer(job, "more".into()).await.unwrap();
            let allow = Decision::AllowOnce {
                option_id: "once".into(),
            };
            assert!(
                agent
                    .decide_permission(
                        job,
                        req.request_id.clone(),
                        Decision::AllowOnce {
                            option_id: "all".into()
                        }
                    )
                    .await
                    .is_err()
            );
            assert!(
                agent
                    .decide_permission(
                        JobRef(uuid::Uuid::new_v4()),
                        req.request_id.clone(),
                        allow.clone()
                    )
                    .await
                    .is_err()
            );
            agent
                .decide_permission(job, req.request_id.clone(), allow.clone())
                .await
                .unwrap();
            let UplinkEvent::Permission(new) = next(&agent).await else {
                panic!("expected second permission")
            };
            assert!(
                agent
                    .decide_permission(job, req.request_id, allow)
                    .await
                    .is_err()
            );
            agent
                .decide_permission(
                    job,
                    new.request_id,
                    Decision::RejectOnce {
                        option_id: "deny".into(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                next(&agent).await,
                UplinkEvent::Finished {
                    job_ref: job,
                    outcome: CommandOutcome::Completed
                }
            );
        }
    }

    use deskdive::{
        config::{UplinkConfig, UplinkKind},
        daemon::{acp::AcpPreset, uplink::from_config},
    };

    #[test]
    fn presets_are_opt_in_and_commands_are_validated_before_launch() {
        for (preset, executable, argv) in [
            (AcpPreset::Codex, "codex-acp", vec![]),
            (AcpPreset::ClaudeCode, "claude-agent-acp", vec![]),
            (AcpPreset::QwenCode, "qwen", vec!["--acp"]),
            (AcpPreset::GeminiCli, "gemini", vec!["--acp"]),
            (AcpPreset::QoderCli, "qodercli", vec!["--acp"]),
        ] {
            let mut config = preset.config();
            assert_eq!(config.kind, UplinkKind::Acp);
            assert_eq!(config.executable, executable);
            assert_eq!(config.argv, argv);
            assert!(from_config(&config).is_err());
            config.enabled = true;
            assert!(from_config(&config).unwrap().capabilities().permissions);
        }
        for (executable, arg) in [
            ("", ""),
            ("bad\rname", ""),
            ("qwen", "bad\0arg"),
            ("gemini", "bad\narg"),
            ("tool", "--key=sk-test"),
            ("tool", "--api-key=private"),
            ("/bin/sh", "-c"),
            ("npx", "agent"),
            ("cmd.exe", "/C"),
        ] {
            assert!(
                from_config(&UplinkConfig {
                    enabled: true,
                    kind: UplinkKind::Acp,
                    executable: executable.into(),
                    argv: vec![arg.into()],
                })
                .is_err()
            );
        }
    }
}

use deskdive::{
    config::{AppConfig, persist::save_runtime_settings},
    control::{ActionPacing, ExecutionMode},
};
#[test]
fn save_preserves_comments_and_provider_references_and_refuses_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let source = "version=1\n[routing]\n[providers.shared]\nkind='openai'\napi_key_env='MY_KEY'\n# retained\n[control]\npacing='fast' # keep me\n";
    std::fs::write(&path, source).unwrap();
    let settings = RuntimeSettings {
        mode: ExecutionMode::Guide,
        pacing: ActionPacing::Calm,
        motion_trail: false,
        ..Default::default()
    };
    save_runtime_settings(&path, &settings).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("api_key_env='MY_KEY'\n# retained") && text.contains("# keep me"));
    let loaded = AppConfig::from_file(&path).unwrap();
    assert_eq!(loaded.control.execution_mode, ExecutionMode::Guide);
    assert_eq!(loaded.control.pacing, ActionPacing::Calm);
    assert!(!loaded.ui.motion_trail);
    let invalid = source.replace("MY_KEY", "sk-abcdefghijklmnopqrstuvwxyz123456");
    std::fs::write(&path, &invalid).unwrap();
    assert!(save_runtime_settings(&path, &settings).is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), invalid);
}

#[path = "control_support.rs"]
pub mod support;
use deskdive::{
    config::RecordingSettings,
    overlay::{FakeOverlay, panel::PanelAction},
    recording::{FakeRecordingBackend, RecordingController, RecordingState},
    telemetry::JsonlLedger,
};
use std::sync::Arc;
async fn resident(dir: &std::path::Path) -> DaemonServer {
    let control = Arc::new(support::Harness::default()).start().await;
    DaemonServer::new(
        control,
        Arc::new(FakeOverlay::new()),
        dir.join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.join("ledger")).unwrap(),
    )
    .unwrap()
}

fn recorder(dir: &std::path::Path, backend: FakeRecordingBackend) -> RecordingController {
    RecordingController::with_backend(
        RecordingSettings {
            output_dir: Some(dir.join("recordings").display().to_string()),
            ..Default::default()
        },
        None,
        None,
        Arc::new(backend),
    )
}

use deskdive::{
    overlay::panel::QuickPanel,
    tray::{TrayAvailability, TrayHost},
};
use tokio::sync::watch;

struct Tray(watch::Sender<QuickPanel>);
impl TrayHost for Tray {
    fn availability(&self) -> watch::Receiver<TrayAvailability> {
        watch::channel(TrayAvailability::Available).1
    }
    fn actions(&self) -> futures::stream::BoxStream<'static, PanelAction> {
        Box::pin(futures::stream::pending())
    }
    fn update(&self, panel: QuickPanel) -> std::io::Result<()> {
        self.0.send_replace(panel);
        Ok(())
    }
}

#[tokio::test]
async fn recording_notifications_reuse_the_panel_until_a_settings_change() {
    if !isolated_home("recording_notifications_reuse_the_panel_until_a_settings_change") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut panels) = watch::channel(QuickPanel::default());
    let controller = recorder(dir.path(), FakeRecordingBackend::default());
    let server = DaemonServer::new_with_options(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
        None,
        Some(Arc::new(Tray(tx))),
        None,
        None,
    )
    .unwrap()
    .with_recording(controller.clone());
    let background = server.run_background();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        panels.changed().await.unwrap();
        let mut expected = panels.borrow_and_update().clone();
        assert!(expected.recording.include_hud);
        // A fresh skin scan would see the new pack on the next watch notification.
        let skin = deskdive::config::default_config_dir()
            .unwrap()
            .join("skins/testpack");
        std::fs::create_dir_all(&skin).unwrap();
        std::fs::write(skin.join("skin.toml"), "").unwrap();
        controller.update_settings(RecordingSettings {
            include_hud: false,
            ..Default::default()
        });
        panels.wait_for(|p| !p.recording.include_hud).await.unwrap();
        expected.recording = controller.status();
        assert_eq!(*panels.borrow(), expected);
        assert_eq!(
            server.request(IpcRequest::RecordStatus).await,
            IpcResponse::Recording(expected.recording)
        );
        server.panel_action(PanelAction::ToggleMute).await;
        panels.wait_for(|p| p.settings.muted).await.unwrap();
        assert!(
            panels
                .borrow()
                .available_skins
                .iter()
                .any(|s| s.as_str() == "testpack")
        );
    })
    .await
    .unwrap();
    server.cancellation_token().cancel();
    background.await.unwrap();
}

#[tokio::test]
async fn recording_ipc_and_panel_share_one_optional_controller() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    assert!(matches!(server.request(IpcRequest::RecordStatus).await,
        IpcResponse::Error { code, .. } if code == "unavailable"));
    let controller = recorder(dir.path(), FakeRecordingBackend::default().with_audio(true));
    let server = server.with_recording(controller.clone());
    assert!(matches!(server.request(IpcRequest::RecordStop).await,
        IpcResponse::Error { code, .. } if code == "not_active"));
    let started = server.request(IpcRequest::RecordStart).await;
    assert_eq!(started, IpcResponse::Recording(controller.status()));
    assert!(controller.status().is_active() && controller.status().has_audio);
    assert!(
        matches!(server.panel_action(PanelAction::StartRecording).await,
        IpcResponse::Error { code, .. } if code == "already_active")
    );
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert!(status.grant_owner.is_none());
    assert_eq!(status.recording.state, RecordingState::Recording);
    assert_eq!(
        server.request(IpcRequest::RecordStatus).await,
        IpcResponse::Recording(status.recording)
    );
    assert!(
        matches!(server.panel_action(PanelAction::StopRecording).await,
        IpcResponse::Recording(s) if s.state == RecordingState::Idle && s.last_file.is_some())
    );
    assert!(
        matches!(server.panel_action(PanelAction::StartRecording).await,
        IpcResponse::Recording(s) if s.is_active())
    );
    assert!(matches!(server.request(IpcRequest::RecordStop).await,
        IpcResponse::Recording(s) if s.state == RecordingState::Idle && s.last_file.is_some()));
}

#[tokio::test]
async fn recording_requests_pick_up_saved_preferences_without_restarting() {
    use deskdive::config::persist::save_recording_settings;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let controller = recorder(dir.path(), FakeRecordingBackend::default());
    let original = controller.status();
    assert!(original.include_hud);
    let server = resident(dir.path()).await.with_recording(controller);
    let output = dir.path().join("other");
    let settings = RecordingSettings {
        output_dir: Some(output.display().to_string()),
        include_hud: false,
        max_disk_mb: Some(1),
    };
    save_recording_settings(&path, &settings).unwrap();
    let IpcResponse::Recording(idle) = server.request(IpcRequest::RecordStatus).await else {
        panic!()
    };
    assert_eq!(idle.output_dir, settings.output_dir);
    assert!(!idle.include_hud);

    // Each entry point must pick up edits independently.
    save_recording_settings(
        &path,
        &RecordingSettings {
            output_dir: original.output_dir.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert_eq!(status.recording, original);
    save_recording_settings(&path, &settings).unwrap();
    let IpcResponse::Recording(active) = server.request(IpcRequest::RecordStart).await else {
        panic!()
    };
    assert!(active.is_active() && !active.include_hud);
    assert_eq!(active.output_dir, settings.output_dir);
    let IpcResponse::Recording(stopped) = server.request(IpcRequest::RecordStop).await else {
        panic!()
    };
    let file = std::path::PathBuf::from(stopped.last_file.unwrap());
    assert_eq!(file.parent(), Some(output.as_path()));
    std::fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_len(1024 * 1024)
        .unwrap();
    // A partially edited file must leave the last valid cap in force.
    std::fs::write(&path, "[recording").unwrap();
    assert!(matches!(server.request(IpcRequest::RecordStart).await,
        IpcResponse::Error { code, .. } if code == "disk_full"));
}

#[tokio::test]
async fn shutdown_revokes_control_and_releases_inputs_before_recording_finishes() {
    use deskdive::control::SessionState;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(support::Harness::default());
    let controller = recorder(
        dir.path(),
        FakeRecordingBackend::default().with_stop_delay(Duration::from_millis(500)),
    );
    let mut changes = controller.subscribe();
    let server = DaemonServer::new(
        io.start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap()
    .with_recording(controller.clone());
    let background = server.run_background();
    let control = server.control();
    let _grant = control
        .acquire_grant(GrantOwner::Cli, None)
        .await
        .unwrap()
        .unwrap();
    let before = control.status().await.unwrap();
    assert_eq!(before.grant_owner, Some(GrantOwner::Cli));
    assert!(
        matches!(server.request(IpcRequest::RecordStart).await, IpcResponse::Recording(s) if s.is_active())
    );
    io.trace.lock().unwrap().clear();
    server.cancellation_token().cancel();
    tokio::time::timeout(
        Duration::from_secs(3),
        changes.wait_for(|s| s.state == RecordingState::Stopping),
    )
    .await
    .unwrap()
    .unwrap();
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Terminated);
    assert_ne!(before.execution_epoch, after.execution_epoch);
    assert!(after.grant_owner.is_none());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(!background.is_finished());
    background.await.unwrap();
    assert_eq!(controller.status().state, RecordingState::Idle);
    assert!(controller.status().last_file.is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn default_ipc_socket_serves_short_and_long_homes() {
    use std::{
        env, fs,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        path::PathBuf,
    };

    if let Some(expected) = env::var_os("DESKDIVE_TEST_SOCKET") {
        let endpoint = default_ipc_endpoint();
        assert_eq!(endpoint, PathBuf::from(expected));
        let server = resident(&env::home_dir().unwrap()).await;
        let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
        let dir = endpoint.parent().unwrap();
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        assert!(matches!(
            LocalIpcClient::connect_default()
                .request(IpcRequest::Status)
                .await
                .unwrap(),
            IpcResponse::Status(_)
        ));
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
        return;
    }

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let short = root.path();
    fs::set_permissions(short, fs::Permissions::from_mode(0o700)).unwrap();
    let long = short.join("家".repeat(41));
    fs::create_dir(&long).unwrap();
    let link = short.join("link");
    symlink(short, &link).unwrap();
    let public = short.join("public");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o777)).unwrap();

    let preferred = long.join(".config/deskdive/run/deskdive.sock");
    let hash = xxhash_rust::xxh3::xxh3_64(preferred.as_os_str().as_encoded_bytes());
    let uid = short.metadata().unwrap().uid();
    let original = short.join(".config/deskdive/run/deskdive.sock");
    let xdg = short.join(format!("deskdive-{hash:016x}/daemon.sock"));
    let fallback = PathBuf::from(format!("/tmp/deskdive-{uid}-{hash:016x}/daemon.sock"));
    let name = "default_ipc_socket_serves_short_and_long_homes";
    for (home, runtime, expected) in [
        (short, Some(short), &original),
        (&long, Some(short), &xdg),
        (&long, None, &fallback),
        (&long, Some(&link), &fallback),
        (&long, Some(&public), &fallback),
        (&long, Some(&long), &fallback),
    ] {
        let mut child = std::process::Command::new(env::current_exe().unwrap());
        child
            .args(["--exact", name, "--test-threads=1", "-q"])
            .env("HOME", home)
            .env("DESKDIVE_TEST_SOCKET", expected)
            .env_remove("XDG_RUNTIME_DIR");
        if let Some(runtime) = runtime {
            child.env("XDG_RUNTIME_DIR", runtime);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }
    fs::remove_dir_all(fallback.parent().unwrap()).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn private_socket_recovers_dead_instance_and_shuts_down() {
    use std::{
        env, fs,
        io::ErrorKind,
        os::unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt},
            net::{UnixListener, UnixStream},
        },
        path::Path,
        process::Command,
    };

    const TEST: &str = "private_socket_recovers_dead_instance_and_shuts_down";
    const CONTENDER: &str = "DESKDIVE_TEST_BUSY_SOCKET";
    if let Some(endpoint) = env::var_os(CONTENDER) {
        let dir = tempfile::tempdir().unwrap();
        let error = spawn_ipc_server(endpoint, resident(dir.path()).await).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AddrInUse);
        return;
    }

    // A parallel test can fork between bind and drop, keeping the listener alive until exec.
    if !isolated_home(TEST) {
        return;
    }
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run = dir.path().join("run");
    fs::DirBuilder::new().mode(0o750).create(&run).unwrap();
    let endpoint = run.join("local.sock");
    let lock_path = run.join("local.sock.lock");
    let identity = |path: &Path| {
        let meta = path.symlink_metadata().unwrap();
        (meta.dev(), meta.ino())
    };
    let assert_in_use = |state: &str| {
        let before = identity(&endpoint);
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1", "-q"])
            .env(CONTENDER, &endpoint)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{state} contender returned {output:?}"
        );
        assert_eq!(identity(&endpoint), before, "{state}");
    };

    // An extra descriptor keeps an unrelated listener reachable without the daemon lock.
    let listener = UnixListener::bind(&endpoint).unwrap();
    let inherited = listener.try_clone().unwrap();
    drop(listener);
    assert_in_use("live listener without a lock");
    drop(inherited);
    assert_eq!(
        UnixStream::connect(&endpoint).unwrap_err().kind(),
        ErrorKind::ConnectionRefused
    );

    // Even a refused endpoint must survive contention until the owner releases the lock.
    let lock = fs::File::options().write(true).open(&lock_path).unwrap();
    let lock_id = identity(&lock_path);
    lock.try_lock().unwrap();
    assert_in_use("stale socket with a held lock");
    lock.unlock().unwrap();

    let server = resident(dir.path()).await;
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
    assert_in_use("running daemon");
    assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
    assert_eq!(identity(&lock_path), lock_id);
    assert!(endpoint.symlink_metadata().unwrap().file_type().is_socket());
    let uid = dir.path().metadata().unwrap().uid();
    for (path, mode) in [(&run, 0o700), (&endpoint, 0o600), (&lock_path, 0o600)] {
        let meta = path.symlink_metadata().unwrap();
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.mode() & 0o777, mode);
    }
    let peer = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
    assert_eq!(peer.peer_cred().unwrap().uid(), uid);
    drop(peer);

    let client = LocalIpcClient::new(&endpoint);
    let IpcResponse::Status(status) = client.request(IpcRequest::Status).await.unwrap() else {
        panic!()
    };
    let instance = status.instance.unwrap();
    assert_eq!(&instance, server.instance());
    assert_eq!(instance.pid, std::process::id());
    assert_eq!(
        instance.protocol_version,
        deskdive::host::IPC_PROTOCOL_VERSION
    );
    assert_eq!(
        client.request(IpcRequest::Shutdown).await.unwrap(),
        IpcResponse::Accepted
    );
    task.await.unwrap().unwrap();
    assert_eq!(
        endpoint.symlink_metadata().unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(identity(&lock_path), lock_id);
    lock.try_lock().unwrap();
}

#[tokio::test]
async fn settings_are_versioned_and_only_panel_can_relax_mode() {
    if !isolated_home("settings_are_versioned_and_only_panel_can_relax_mode") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let mut changes = server.settings();
    let patch = |mode| {
        IpcRequest::UpdateSettings(RuntimeSettingsPatch {
            mode: Some(mode),
            ..Default::default()
        })
    };
    assert!(matches!(
        server.request(patch(ExecutionMode::Guide)).await,
        IpcResponse::Settings(_)
    ));
    changes.changed().await.unwrap();
    assert_eq!(changes.borrow().mode, ExecutionMode::Guide);
    assert!(matches!(
        server.request(patch(ExecutionMode::Standard)).await,
        IpcResponse::Error { .. }
    ));
    let runtime = deskdive::config::default_config_dir().unwrap().join("run");
    let other = deskdive::control::DesktopClaim::try_acquire(&runtime).unwrap();
    assert!(
        matches!(server.panel_action(PanelAction::SetMode(ExecutionMode::Standard)).await,
        IpcResponse::Error { code, .. } if code == "busy")
    );
    assert_eq!(changes.borrow().mode, ExecutionMode::Guide);
    drop(other);
    assert!(matches!(
        server
            .panel_action(PanelAction::SetMode(ExecutionMode::Standard))
            .await,
        IpcResponse::Settings(_)
    ));
    assert!(deskdive::control::DesktopClaim::try_acquire(&runtime).is_err());
    assert_eq!(changes.borrow().revision, 2);
    assert_eq!(
        AppConfig::from_file(dir.path().join("config.toml"))
            .unwrap()
            .control
            .execution_mode,
        ExecutionMode::Standard
    );
}

#[tokio::test]
async fn memory_is_scoped_private_and_rejects_sensitive_lines() {
    if !isolated_home("memory_is_scoped_private_and_rejects_sensitive_lines") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let append = |text: &str| IpcRequest::MemoryAppend {
        profile: None,
        entry: text.into(),
    };
    assert!(matches!(
        server.request(append("token=private")).await,
        IpcResponse::Error { .. }
    ));
    let IpcResponse::Memory { entries, .. } = server.request(append("Use large text")).await else {
        panic!()
    };
    assert_eq!(entries, ["Use large text"]);
    let path = deskdive::config::default_config_dir()
        .unwrap()
        .join("memory/default.md");
    assert!(!dir.path().join("memory").exists());
    assert!(!dir.path().join("skins").exists());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "Use large text");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(
        matches!(server.request(IpcRequest::MemoryRead{profile:Some("second".parse().unwrap())}).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    assert!(
        matches!(server.request(IpcRequest::MemoryForget{profile:None,revision:None,index:0}).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    assert!(
        matches!(server.request(IpcRequest::MemoryReload).await,IpcResponse::Memory{entries,..} if entries.is_empty())
    );
    let IpcResponse::Memory { revision, .. } = server
        .request(IpcRequest::MemoryAppend {
            profile: None,
            entry: "keep line".into(),
        })
        .await
    else {
        panic!()
    };
    assert!(matches!(
        server
            .request(IpcRequest::MemoryForget {
                profile: None,
                revision: Some(deskdive::config::MemoryRevision(revision.0 + 1)),
                index: 0,
            })
            .await,
        IpcResponse::Error { code, .. } if code == "revision_conflict"
    ));
    assert!(matches!(
        server
            .request(IpcRequest::MemoryForget {
                profile: None,
                revision: Some(revision),
                index: 0,
            })
            .await,
        IpcResponse::Memory { entries, .. } if entries.is_empty()
    ));
}

#[tokio::test]
async fn stricter_mode_interrupts_a_turn_even_after_client_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(support::Harness::default());
    let control = io.start().await;
    let server = DaemonServer::new(
        control.clone(),
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let caller = server.clone();
    let task = tokio::spawn(async move { caller.prompt(GrantOwner::Voice, "draft".into()).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while io.brains.lock().unwrap().is_empty() {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    task.abort();
    assert_eq!(
        server
            .request(IpcRequest::Prompt {
                text: "other".into()
            })
            .await,
        IpcResponse::Busy {
            owner: GrantOwner::Voice
        }
    );
    server
        .panel_action(PanelAction::SetMode(ExecutionMode::Guide))
        .await;
    assert_eq!(
        control.status().await.unwrap().state,
        deskdive::control::SessionState::Paused
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while server
            .control()
            .status()
            .await
            .unwrap()
            .grant_owner
            .is_some()
        {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    assert_eq!(
        server.request(IpcRequest::Resume).await,
        IpcResponse::Accepted
    );
    assert!(
        matches!(server.request(IpcRequest::ReplayHistory{session_id:uuid::Uuid::new_v4(),timestamp_ms:None}).await,IpcResponse::Error{code,..} if code=="history_not_found")
    );
    assert!(matches!(
        server.request(IpcRequest::ResetSession).await,
        IpcResponse::Reset(_)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn only_the_active_agent_card_can_authorize_a_job() {
    use deskdive::{
        config::{UplinkConfig, UplinkKind},
        control::SessionResetOutcome,
        overlay::{Overlay, OverlayEvent, TrustedPresentation},
    };
    use uplink_tests::wire::{ACP, agent};
    let (dir, _) = agent(
        UplinkKind::Acp,
        &format!(
            r#"{ACP}
assert read()["result"]["outcome"]=={{"outcome":"selected","optionId":"once"}}
rpc(id=req["id"],result={{"stopReason":"end_turn"}})
again=read()
assert again["method"]=="session/prompt" and again["params"]["prompt"][0]["text"]=="continue"
open(__file__+".approved","w").close()
rpc(id=again["id"],result={{"stopReason":"end_turn"}})
"#
        ),
    );
    let script = dir.path().join("stdio fixture.py");
    let mut config = AppConfig::from_toml_str(
        "version=1\n[routing]\nbrain='primary'\n[providers.primary]\nkind='ollama'\nmodel='qwen-local'\n",
    )
    .unwrap();
    config.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::Acp,
            executable: "python3".into(),
            argv: vec![script.display().to_string()],
        },
    );
    let overlay = Arc::new(FakeOverlay::new());
    let desktop = Arc::new(deskdive::desktop::FakeDesktop::new());
    let control = deskdive::control::start_control(
        support::config(),
        desktop.clone(),
        overlay.clone(),
        None,
        deskdive::models::routing::build_models(&Default::default()).unwrap(),
    )
    .await
    .unwrap();
    let server = DaemonServer::new(
        control,
        overlay.clone(),
        dir.path().join("config.toml"),
        &config,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(dir.path().join("run/daemon.sock"), server.clone()).unwrap();
    let IpcResponse::Prompted(receipt) = server
        .request(IpcRequest::UplinkPrompt {
            name: "agent".into(),
            text: "go".into(),
        })
        .await
    else {
        panic!()
    };
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while overlay.active_trusted().is_none() {
            tokio::task::yield_now().await
        }
        let Some(TrustedPresentation::AgentPermission {
            presentation_id,
            request,
            ..
        }) = overlay.active_trusted()
        else {
            panic!()
        };
        assert_eq!(request.job_ref, receipt.job_ref);
        assert_eq!(
            server
                .request(IpcRequest::UplinkSteer {
                    job_ref: receipt.job_ref,
                    text: "continue".into()
                })
                .await,
            IpcResponse::Steered(SteerReceipt {
                job_ref: receipt.job_ref,
                delivery: SteerDelivery::Queued
            })
        );
        desktop.inject_physical(deskdive::desktop::InputKind::Motion { dx: 90., dy: 30. });
        assert_eq!(
            server.control().status().await.unwrap().grant_owner,
            Some(GrantOwner::Uplink)
        );
        let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
            panic!()
        };
        assert_eq!(status.active_route.as_deref(), Some("primary/qwen-local"));
        assert_eq!(status.active_jobs, 1);
        assert!(status.permission_pending);
        assert_eq!(
            server.request(IpcRequest::ResetSession).await,
            IpcResponse::Reset(SessionResetOutcome::AgentPermissionActive)
        );
        assert_eq!(
            server
                .request(IpcRequest::Prompt {
                    // A local command reaches grant admission with this disabled Brain.
                    text: "scroll down".into()
                })
                .await,
            IpcResponse::Busy {
                owner: GrantOwner::Uplink
            }
        );
        assert_eq!(
            server.panel_action(PanelAction::ShowAgentPermission).await,
            IpcResponse::Accepted
        );
        assert!(matches!(
            server
                .request(IpcRequest::UplinkCancel {
                    job_ref: JobRef(uuid::Uuid::new_v4())
                })
                .await,
            IpcResponse::Error { .. }
        ));
        let choose = |presentation_id, option: &str| OverlayEvent::AgentPermissionDecided {
            presentation_id,
            decision: AgentPermissionDecision::AllowOnce {
                option_id: option.into(),
            },
        };
        overlay.emit(choose(presentation_id + 1, "once"));
        overlay.emit(choose(presentation_id, "all"));
        overlay.emit(choose(presentation_id, "once"));
        while server
            .control()
            .status()
            .await
            .unwrap()
            .grant_owner
            .is_some()
        {
            tokio::task::yield_now().await
        }
        assert!(script.with_extension("py.approved").exists());
        assert!(overlay.active_trusted().is_none());
    })
    .await
    .unwrap();
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn toggle_mute_silences_and_restores_microphone_state() {
    use deskdive::control::SessionState;
    let dir = tempfile::tempdir().unwrap();
    let mut harness = support::Harness::default();
    harness.capabilities.speech_input = true;
    let harness = Arc::new(harness);
    let control = harness.start().await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    let server = DaemonServer::new(
        control.clone(),
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(server.settings().borrow().muted);
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(!server.settings().borrow().muted);
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
}

#[tokio::test]
async fn mcp_over_ipc_respects_shared_grant_and_readonly_resume() {
    use deskdive::control::SessionState;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    struct ServerIpc(DaemonServer);
    impl DaemonIpc for ServerIpc {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            let server = self.0.clone();
            Box::pin(async move { Ok(server.request(request).await) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let ipc: Arc<dyn DaemonIpc> = Arc::new(ServerIpc(server.clone()));
    let mcp_task = tokio::spawn(deskdive::mcp::serve_rw_over_ipc(
        ipc,
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut reader = BufReader::new(cli_r);
    let mut line = String::new();
    let rpc = |id: u64, method: &str, params: serde_json::Value| {
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
    };

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    1,
                    "initialize",
                    serde_json::json!({"protocolVersion":"2025-11-25"})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.contains("\"serverInfo\""));

    let grant = server
        .control()
        .acquire_grant(GrantOwner::Voice, None)
        .await
        .unwrap()
        .unwrap();
    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    2,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"wait":{"secs":0,"nanos":1000000}}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let busy: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(busy["error"]["code"], -32002);
    server.control().release_grant(grant.id).await.unwrap();

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    3,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"wait":{"secs":0,"nanos":1000000}}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let ok: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ok["result"]["structuredContent"]["status"], "executed");

    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    4,
                    "tools/call",
                    serde_json::json!({"name":"session_resume","arguments":{}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let blocked: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(blocked["error"]["code"], -32001);
    assert_eq!(blocked["error"]["data"]["state"], "paused");
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert_eq!(status.session.state, SessionState::Paused);
    cli_w.shutdown().await.unwrap();
    drop(cli_w);
    drop(reader);
    mcp_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn priced_turns_persist_individual_costs_and_replayable_click_history() {
    use deskdive::control::{Action, CommandOrigin, ControlHandle, ControlRuntime, Update};
    use deskdive::desktop::{MouseButton, NormPoint};
    use deskdive::models::brain::Usage;
    use deskdive::models::{
        Brain, BrainEvent, BrainInput, Ctx, Input, Output, Target,
        routing::{RoutingConfig, build_models},
    };
    use deskdive::telemetry::{
        TelemetrySink,
        history::{HistoryAction, HistoryDescriptor},
        quote_micro_usd,
    };
    use std::sync::Mutex;

    let dir = tempfile::tempdir().unwrap();
    struct MeteredBrain {
        inner: Arc<support::Harness>,
        usage: Mutex<Usage>,
    }
    impl Brain for MeteredBrain {
        fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
            self.inner.open(ctx, input)
        }
        fn usage(&self) -> Usage {
            *self.usage.lock().unwrap()
        }
    }

    let harness = Arc::new(support::Harness::default());
    let metered = Arc::new(MeteredBrain {
        inner: harness.clone(),
        usage: Mutex::new(Usage::default()),
    });
    let ledger = Arc::new(JsonlLedger::new(dir.path().join("telemetry")).unwrap());
    let runtime = ControlRuntime {
        voice_output: None,
        pricing: Some(Arc::new(|u| quote_micro_usd("openai", "gpt-4o", &u))),
        telemetry: Some((
            ledger.clone() as Arc<dyn TelemetrySink>,
            "openai".into(),
            "gpt-4o".into(),
        )),
        session_meter: None,
        tray: None,
        handle_panel_locally: false,
    };
    let mut default_models = build_models(&RoutingConfig::default()).unwrap();
    default_models.brain = metered.clone();
    default_models.speech = harness.clone();
    default_models.motor = harness.clone();
    default_models.verify = harness.clone();
    let control = ControlHandle::start_with_runtime(
        support::config(),
        harness.clone(),
        harness.clone(),
        None,
        default_models,
        runtime,
    )
    .await
    .unwrap();

    for (turn_idx, cum_in) in [(1usize, 1_000_u64), (2, 1_500)] {
        let cmd = control.command_with_origin(CommandOrigin::Cli, format!("click {turn_idx}"));
        tokio::pin!(cmd);
        let obs_id = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                {
                    let inputs = harness.brain_inputs.lock().unwrap();
                    if inputs
                        .iter()
                        .filter(|i| matches!(i, BrainInput::Observation { .. }))
                        .count()
                        >= turn_idx
                        && harness.brains.lock().unwrap().len() >= turn_idx
                    {
                        let last_obs = inputs.iter().rev().find_map(|i| match i {
                            BrainInput::Observation { observation, .. } => {
                                Some(observation.observation_id)
                            }
                            _ => None,
                        });
                        if let Some(id) = last_obs {
                            return id;
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::task::yield_now() => {}
                    r = &mut cmd => panic!("command ended early: {r:?}"),
                }
            }
        })
        .await
        .unwrap();
        let (ctx, tx) = {
            let brains = harness.brains.lock().unwrap();
            let last = brains.last().unwrap();
            (last.0.clone(), last.1.clone())
        };
        let status = control.status().await.unwrap();
        *metered.usage.lock().unwrap() = Usage {
            input_tokens: cum_in,
            text_input_tokens: cum_in,
            output_tokens: 200 * turn_idx as u64,
            text_output_tokens: 200 * turn_idx as u64,
            ..Default::default()
        };
        tx.unbounded_send(BrainEvent::Update {
            envelope: deskdive::control::Envelope {
                session_id: ctx.session_id,
                generation_id: ctx.generation_id,
                scene_revision: status.scene_revision,
                observation_id: Some(obs_id),
                seq: status.next_seq,
                command_id: format!("cmd-{turn_idx}"),
            },
            update: Update::Ready(Action::Click {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                button: MouseButton::Left,
                count: 1,
            }),
        })
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if harness
                    .brain_inputs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|i| matches!(i, BrainInput::ToolResult { command_id, .. } if command_id == &format!("cmd-{turn_idx}")))
                {
                    break;
                }
                tokio::select! {
                    _ = tokio::task::yield_now() => {}
                    r = &mut cmd => panic!("command ended before tool result: {r:?}"),
                }
            }
        })
        .await
        .unwrap();
        tx.unbounded_send(BrainEvent::Finished).unwrap();
        assert!(cmd.await.unwrap().is_success());
    }

    let (usage_rows, history_rows) =
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let u = ledger.usage_records(1).unwrap();
                let h = ledger.history_records(1).unwrap();
                if u.len() == 2 && h.len() == 2 {
                    return (u, h);
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    assert_eq!(usage_rows[0].input_tokens, 1_000);
    assert_eq!(usage_rows[0].micro_usd, Some(4500));
    assert_eq!(usage_rows[1].input_tokens, 500);
    assert_eq!(ledger.usage_summary(1).unwrap().known_micro_usd, 7750);
    for row in &history_rows {
        assert_eq!(
            ledger
                .find_history_steps_at(row.session_id, Some(row.timestamp_ms))
                .unwrap()
                .as_ref(),
            Some(&row.steps)
        );
        assert_eq!(
            ledger
                .find_history_steps_at(row.session_id, Some(0))
                .unwrap(),
            None
        );
    }
    assert_eq!(history_rows.len(), harness.checks.lock().unwrap().len());
    assert_eq!(
        history_rows[0].steps.steps()[0].action,
        HistoryAction::Click
    );
    assert!(matches!(
        history_rows[0].steps.steps()[0].descriptor,
        HistoryDescriptor::Point(_)
    ));
}

#[tokio::test]
async fn observe_and_submit_share_the_daemon_session() {
    use deskdive::control::{Action, Update};
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let IpcResponse::Observation {
        image,
        observation_id,
        ..
    } = server
        .request(IpcRequest::Observe(Default::default()))
        .await
    else {
        panic!()
    };
    assert!(image::load_from_memory(&image).is_ok());
    let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
        panic!()
    };
    assert_eq!(status.session.observation_id, Some(observation_id));
    let action = IpcRequest::Submit {
        envelope: support::envelope(&status.session),
        update: Update::Ready(Action::Wait(std::time::Duration::from_millis(1))),
        owner: None,
    };
    let grant = server
        .control()
        .acquire_grant(GrantOwner::Mcp, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        server.request(action.clone()).await,
        IpcResponse::Busy {
            owner: GrantOwner::Mcp
        }
    );
    server.control().release_grant(grant.id).await.unwrap();
    assert!(matches!(
        server.request(action).await,
        IpcResponse::Submitted(deskdive::host::SubmissionOutcome::Applied {
            verification: deskdive::host::Assessment::NotRequested,
            ..
        })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_drains_active_agent_before_returning() {
    use deskdive::config::{UplinkConfig, UplinkKind};
    let (dir, _) = uplink_tests::wire::agent(
        UplinkKind::LocalStream,
        r#"
job=read()
assert read()=={"type":"cancel","job_ref":job["job_ref"]}
open(__file__+".cancelled","w").close()
"#,
    );
    let script = dir.path().join("stdio fixture.py");
    let mut config = AppConfig::default();
    config.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::LocalStream,
            executable: "python3".into(),
            argv: vec![script.display().to_string()],
        },
    );
    let server = DaemonServer::new(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &config,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(dir.path().join("run/daemon.sock"), server.clone()).unwrap();
    assert!(matches!(
        server
            .request(IpcRequest::UplinkPrompt {
                name: "agent".into(),
                text: "go".into()
            })
            .await,
        IpcResponse::Prompted(_)
    ));
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
    assert!(script.with_extension("py.cancelled").exists());
    assert!(
        matches!(server.request(IpcRequest::UplinkList).await,IpcResponse::Uplinks(list) if list[0].active_job.is_none())
    );
}

#[tokio::test]
async fn panel_mute_blocks_voice_without_persisting_it() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    server.panel_action(PanelAction::ToggleMute).await;
    assert!(server.settings().borrow().muted);
    assert!(!dir.path().join("config.toml").exists());
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        server.prompt(GrantOwner::Voice, "scroll down".into()),
    )
    .await
    .unwrap();
    assert!(matches!(reply,IpcResponse::Error{code,..} if code=="muted"));
    assert_eq!(server.control().status().await.unwrap().grant_owner, None);
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_rejects_forged_requests_and_oversized_frames_before_dispatch() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("run/daemon.sock");
    let server = resident(dir.path()).await;
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
    for value in [
        serde_json::json!({"allow_once":{"option_id":"allow"}}),
        serde_json::json!({"replay_history":{"session_id":uuid::Uuid::new_v4(),"steps":[]}}),
        serde_json::json!({"get_credentials":{"name":"agent"}}),
        serde_json::Value::Null,
    ] {
        let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        if value.is_null() {
            stream.write_u32(u32::MAX).await.unwrap();
        } else {
            let bytes = rmp_serde::to_vec_named(&value).unwrap();
            stream.write_u32(bytes.len() as u32).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
        }
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), stream.read_u8())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }
    assert!(matches!(
        LocalIpcClient::new(endpoint)
            .request(IpcRequest::Status)
            .await
            .unwrap(),
        IpcResponse::Status(_)
    ));
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn dry_run_submit_over_daemon_ipc_preserves_planned_outcome_for_mcp() {
    use deskdive::control::ExecutionMode;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    struct ServerIpc(DaemonServer);
    impl DaemonIpc for ServerIpc {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            let server = self.0.clone();
            Box::pin(async move { Ok(server.request(request).await) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let io = Arc::new(support::Harness::default());
    let mut cfg = support::config();
    cfg.execution_mode = ExecutionMode::DryRun;
    let control = io.start_with_config(cfg).await;
    let mut app = AppConfig::default();
    app.control.execution_mode = ExecutionMode::DryRun;
    let server = DaemonServer::new(
        control,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &app,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let ipc: Arc<dyn DaemonIpc> = Arc::new(ServerIpc(server));
    let mcp_task = tokio::spawn(deskdive::mcp::serve_rw_over_ipc(
        ipc,
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut reader = BufReader::new(cli_r);
    let mut line = String::new();
    let rpc = |id: u64, method: &str, params: serde_json::Value| {
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
    };

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    1,
                    "initialize",
                    serde_json::json!({"protocolVersion":"2025-11-25"})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();

    cli_w
        .write_all(
            format!(
                "{}\n",
                rpc(
                    2,
                    "tools/call",
                    serde_json::json!({"name":"desktop_act","arguments":{"action":{"text":"dry-run remote"}}})
                )
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    let content = &reply["result"]["structuredContent"];
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(content["status"], "planned");
    assert_eq!(content["executed"], false);
    assert!(content["observation_id"].as_u64().is_some());
    assert!(io.applied.lock().unwrap().is_empty());

    cli_w.shutdown().await.unwrap();
    drop(cli_w);
    drop(reader);
    mcp_task.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_v2_rejects_v1_mutations_and_keeps_status_compatible() {
    use deskdive::{daemon::ipc::IpcWireRequest, i18n::Locale};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("run/daemon.sock");
    let server = resident(dir.path()).await;
    assert!(
        matches!(server.panel_action(PanelAction::SetLocale(Locale::Ru)).await,
        IpcResponse::Settings(s) if s.locale == Locale::Ru)
    );
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();

    // Baseline 69842ca also speaks v2 but cannot deserialize "ru".
    for bytes in [
        rmp_serde::to_vec_named(&IpcRequest::Status).unwrap(),
        rmp_serde::to_vec_named(&IpcWireRequest {
            protocol_version: 1,
            request: IpcRequest::Status,
        })
        .unwrap(),
        rmp_serde::to_vec_named(&IpcWireRequest {
            protocol_version: 2,
            request: IpcRequest::Status,
        })
        .unwrap(),
    ] {
        let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        stream.write_u32(bytes.len() as u32).await.unwrap();
        stream.write_all(&bytes).await.unwrap();
        let mut buf = vec![0; stream.read_u32().await.unwrap() as usize];
        stream.read_exact(&mut buf).await.unwrap();
        let status_resp: IpcResponse = rmp_serde::from_slice(&buf).unwrap();
        assert!(matches!(status_resp, IpcResponse::Status(s) if s.settings.locale == Locale::En));
    }
    let client = LocalIpcClient::new(&endpoint);
    assert!(matches!(client.status().await.unwrap(),
        IpcResponse::Status(s) if s.settings.locale == Locale::Ru));
    for request in [IpcRequest::Status, IpcRequest::StatusCurrent] {
        assert!(matches!(server.request(request).await,
            IpcResponse::Status(s) if s.settings.locale == Locale::Ru));
    }

    let before = server.control().status().await.unwrap();
    for bytes in [
        rmp_serde::to_vec_named(&IpcRequest::Pause).unwrap(),
        rmp_serde::to_vec_named(&IpcWireRequest {
            protocol_version: 1,
            request: IpcRequest::SubmitWithOptions {
                envelope: support::envelope(&before),
                owner: Some(GrantOwner::Mcp),
                update: point_move(),
                options: deskdive::host::SubmitOptions {
                    return_observation: true,
                    ..Default::default()
                },
            },
        })
        .unwrap(),
    ] {
        let mut stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        stream.write_u32(bytes.len() as u32).await.unwrap();
        stream.write_all(&bytes).await.unwrap();
        let mut buf = vec![0; stream.read_u32().await.unwrap() as usize];
        stream.read_exact(&mut buf).await.unwrap();
        assert!(matches!(
            rmp_serde::from_slice::<IpcResponse>(&buf).unwrap(),
            IpcResponse::Error { code, .. } if code == "protocol_mismatch"
        ));
    }
    assert_eq!(server.control().status().await.unwrap(), before);

    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[cfg(unix)]
fn point_move() -> deskdive::control::Update {
    use deskdive::{
        control::{Action, Update},
        desktop::NormPoint,
        models::Target,
    };
    Update::Ready(Action::Move {
        target: Target::Point(NormPoint { x: 0.25, y: 0.5 }),
    })
}

#[cfg(unix)]
#[tokio::test]
async fn status_falls_back_once_when_an_older_v2_daemon_closes_the_stream() {
    use deskdive::{
        daemon::ipc::IpcWireRequest,
        host::{Host, HostError, IpcHost, PostAction, SubmissionOutcome, SubmitOptions},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("old.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    let server = resident(dir.path()).await;
    let owner = Some(GrantOwner::Mcp);
    let header = support::envelope(&server.control().status().await.unwrap());
    let legacy = IpcRequest::Submit {
        envelope: header.clone(),
        update: point_move(),
        owner,
    };
    let peer = async {
        for expected in [
            IpcRequest::StatusCurrent,
            IpcRequest::Status,
            IpcRequest::SubmitCapabilities,
            IpcRequest::SubmitCapabilities,
            IpcRequest::SubmitCapabilities,
            legacy,
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = vec![0; stream.read_u32().await.unwrap() as usize];
            stream.read_exact(&mut bytes).await.unwrap();
            let wire: IpcWireRequest = rmp_serde::from_slice(&bytes).unwrap();
            assert_eq!(wire.protocol_version, 2);
            assert_eq!(wire.request, expected);
            if matches!(expected, IpcRequest::Status | IpcRequest::Submit { .. }) {
                let bytes = rmp_serde::to_vec_named(&server.request(expected).await).unwrap();
                stream.write_u32(bytes.len() as u32).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        }
    };
    let client = async {
        let host = IpcHost::attach(Arc::new(LocalIpcClient::new(endpoint)))
            .await
            .unwrap()
            .unwrap();
        for (post_action, return_observation) in [
            (PostAction::Automatic, true),
            (PostAction::ClientManaged, false),
            (PostAction::ClientManaged, true),
        ] {
            let options = SubmitOptions {
                post_action,
                return_observation,
            };
            let error = host
                .submit_with_options(owner, header.clone(), point_move(), options)
                .await
                .unwrap_err();
            assert!(
                matches!(error, HostError::Unavailable(ref message) if message.contains("unsupported")),
                "{error}"
            );
        }
        let reply = host
            .submit_with_options(owner, header, point_move(), SubmitOptions::default())
            .await
            .unwrap();
        assert!(matches!(reply.outcome, SubmissionOutcome::Applied { .. }));
        assert!(reply.observation.is_none());
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(client, peer)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ipc_prompt_does_not_auto_resume_paused_or_terminated_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    assert_eq!(
        server.request(IpcRequest::Pause).await,
        IpcResponse::Accepted
    );
    let reply = server.prompt(GrantOwner::Cli, "click start".into()).await;
    assert!(matches!(reply, IpcResponse::Error { ref code, .. } if code == "blocked"));
    assert_eq!(
        server.control().status().await.unwrap().state,
        deskdive::control::SessionState::Paused
    );
}

#[cfg(unix)]
#[tokio::test]
async fn acp_denies_without_a_surface_and_cancels_on_pause_and_escape() {
    use deskdive::{
        config::{UplinkConfig, UplinkKind},
        desktop::InputKind,
        overlay::{NoopOverlay, Overlay},
    };
    use uplink_tests::wire::{ACP, agent};
    for scenario in ["headless", "pause", "escape", "external_escape"] {
        let check = if scenario == "headless" {
            ""
        } else {
            "assert read()['method']=='session/cancel'"
        };
        let (dir, _) = agent(
            UplinkKind::Acp,
            &format!(
                r#"{ACP}
{check}
assert read()=={{"jsonrpc":"2.0","id":82,"result":{{"outcome":{{"outcome":"cancelled"}}}}}}
open(__file__+".denied","w").close()
rpc(id=req["id"],result={{"stopReason":"cancelled"}})
"#
            ),
        );
        let script = dir.path().join("stdio fixture.py");
        let mut app = AppConfig::default();
        app.uplinks.insert(
            "agent".into(),
            UplinkConfig {
                enabled: true,
                kind: UplinkKind::Acp,
                executable: "python3".into(),
                argv: vec![script.display().to_string()],
            },
        );
        let desktop = Arc::new(deskdive::desktop::FakeDesktop::new());
        let control = deskdive::control::start_control(
            deskdive::control::ControlConfig {
                interrupt_on_external_input: scenario == "external_escape",
                ..support::config()
            },
            desktop.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            deskdive::models::routing::build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let overlay: Arc<dyn Overlay> = if scenario == "headless" {
            Arc::new(NoopOverlay::new())
        } else {
            Arc::new(FakeOverlay::new())
        };
        let server = DaemonServer::new_with_options(
            control,
            overlay.clone(),
            dir.path().join("app.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
            None,
            None,
            None,
            Some(desktop.clone()),
        )
        .unwrap();
        let task = spawn_ipc_server(dir.path().join("run/a.sock"), server.clone()).unwrap();
        assert!(matches!(
            server
                .request(IpcRequest::UplinkPrompt {
                    name: "agent".into(),
                    text: "go".into()
                })
                .await,
            IpcResponse::Prompted(_)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(6), async {
            if scenario != "headless" {
                while overlay.active_trusted().is_none() {
                    tokio::task::yield_now().await;
                }
                if scenario == "pause" {
                    assert_eq!(
                        server.request(IpcRequest::Pause).await,
                        IpcResponse::Accepted
                    );
                } else {
                    let escape = InputKind::Key {
                        key: "Escape".into(),
                        pressed: true,
                    };
                    desktop.inject(
                        deskdive::desktop::InputSource::ExternalInjected,
                        escape.clone(),
                    );
                    if scenario == "escape" {
                        let IpcResponse::Status(s) =
                            server.request(IpcRequest::StatusCurrent).await
                        else {
                            panic!()
                        };
                        assert_eq!(s.active_jobs, 1);
                        desktop.inject_physical(escape);
                    }
                }
            }
            loop {
                let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
                    panic!()
                };
                if status.active_jobs == 0 {
                    assert!(!status.permission_pending);
                    assert_eq!(status.grant_owner, None);
                    if scenario.ends_with("escape") {
                        use deskdive::control::PauseCause;
                        assert_eq!(
                            status.session.pause_cause,
                            Some(if scenario == "external_escape" {
                                PauseCause::ExternalInput
                            } else {
                                PauseCause::PhysicalTakeover
                            })
                        );
                    }
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("uplink did not cancel on {scenario}"));
        assert!(script.with_extension("py.denied").exists(), "{scenario}");
        assert!(overlay.active_trusted().is_none());
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn listening_replays_only_the_requested_timestamp_on_the_canvas() {
    use deskdive::{
        control::SessionState,
        overlay::{Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene},
        telemetry::{
            HistoryRecord, HistoryStep, TelemetryEvent, TelemetrySink,
            history::{
                HistoryAction, HistoryDescriptor, HistoryDisposition, HistorySteps, HistoryVersion,
            },
        },
    };
    use futures::{future::BoxFuture, stream::BoxStream};
    use std::sync::Mutex;
    #[derive(Default)]
    struct Canvas {
        slot: PresentationSlot,
        shown: Mutex<Vec<HistorySteps>>,
    }
    impl Overlay for Canvas {
        fn presentation_slot(&self) -> &PresentationSlot {
            &self.slot
        }
        fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            unreachable!()
        }
        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            unreachable!()
        }
        fn start_visual_replay(
            &self,
            steps: HistorySteps,
        ) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.shown.lock().unwrap().push(steps);
            Box::pin(async { Ok(()) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut harness = support::Harness::default();
    harness.capabilities.speech_input = true;
    let io = Arc::new(harness);
    let overlay = Arc::new(Canvas::default());
    let ledger = JsonlLedger::new(dir.path().join("ledger")).unwrap();
    let session_id = uuid::Uuid::new_v4();
    for (timestamp_ms, x) in [(1234, 0.25), (5678, 0.75)] {
        let step = HistoryStep {
            version: HistoryVersion::V1,
            action: HistoryAction::Click,
            descriptor: HistoryDescriptor::Point([x, 0.5].try_into().unwrap()),
            display_ref: 1,
            offset_ms: 0,
            disposition: HistoryDisposition::Executed,
            confirmed: false,
            dry_run: false,
        };
        ledger
            .record(TelemetryEvent::History(HistoryRecord {
                timestamp_ms,
                session_id,
                generation_id: 1,
                turn_id: timestamp_ms,
                state: SessionState::Listening,
                elapsed_ms: 10,
                steps: vec![step].try_into().unwrap(),
            }))
            .unwrap();
    }
    let server = DaemonServer::new(
        io.start().await,
        overlay.clone(),
        dir.path().join("custom.toml"),
        &AppConfig::default(),
        ledger,
    )
    .unwrap();
    assert_eq!(
        server.control().status().await.unwrap().state,
        SessionState::Listening
    );
    let replay = |timestamp_ms| IpcRequest::ReplayHistory {
        session_id,
        timestamp_ms: Some(timestamp_ms),
    };
    assert!(
        matches!(server.request(replay(1235)).await,IpcResponse::Error{code,..} if code=="history_not_found")
    );
    assert_eq!(server.request(replay(1234)).await, IpcResponse::Accepted);
    let shown = overlay.shown.lock().unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(
        shown[0].steps()[0].descriptor,
        HistoryDescriptor::Point([0.25, 0.5].try_into().unwrap())
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_steer_and_progress_keep_the_latest_64_entries_and_one_live_panel_line() {
    use deskdive::config::{UplinkConfig, UplinkKind};
    let (dir, _) = uplink_tests::wire::agent(
        UplinkKind::LocalStream,
        r#"
job=read()["job_ref"]
for i in range(1,76):
    send(type="progress",job_ref=job,message=str(i))
send(type="progress",job_ref=job,message="done\n"+"文"*2000)
assert read()=={"type":"steer","job_ref":job,"text":"finish"}
send(type="progress",job_ref=job,message="final")
send(type="finished",job_ref=job,outcome="completed")
"#,
    );
    let mut app = AppConfig::default();
    app.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::LocalStream,
            executable: "python3".into(),
            argv: vec![dir.path().join("stdio fixture.py").display().to_string()],
        },
    );
    let (tx, mut panels) = watch::channel(QuickPanel::default());
    let server = DaemonServer::new_with_options(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &app,
        Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
        None,
        Some(Arc::new(Tray(tx))),
        None,
        None,
    )
    .unwrap();
    let client = LocalIpcClient::new(dir.path().join("run/test.sock"));
    let task = spawn_ipc_server(client.endpoint(), server.clone()).unwrap();
    let IpcResponse::Prompted(PromptReceipt { job_ref }) = client
        .request(IpcRequest::UplinkPrompt {
            name: "agent".into(),
            text: "go".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let progress = |after_seq, limit| IpcRequest::UplinkProgress {
        job_ref,
        after_seq,
        limit,
    };
    let IpcResponse::UplinkProgress(_) = client.request(progress(0, None)).await.unwrap() else {
        panic!("missing progress page")
    };
    let line = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        panels.wait_for(|p| {
            p.uplink_progress
                .as_deref()
                .is_some_and(|s| s.starts_with("done"))
        }),
    )
    .await
    .unwrap()
    .unwrap()
    .uplink_progress
    .clone()
    .unwrap();
    assert!(!line.contains('\n') && line.chars().count() <= 256);
    let IpcResponse::UplinkProgress(page) = client.request(progress(0, Some(3))).await.unwrap()
    else {
        panic!()
    };
    assert!(!page.finished);
    assert_eq!(
        page.entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [13, 14, 15]
    );
    assert_eq!(page.next_cursor, 15);
    let IpcResponse::UplinkProgress(page) = client
        .request(progress(page.next_cursor, Some(1000)))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(page.entries.len(), 61);
    assert_eq!(page.entries[0].message, "16");
    assert_eq!(page.entries.last().unwrap().message, line);
    assert_eq!(page.next_cursor, 76);
    for (id, text) in [(JobRef(uuid::Uuid::new_v4()), "stale"), (job_ref, "  ")] {
        assert!(matches!(
            client
                .request(IpcRequest::UplinkSteer {
                    job_ref: id,
                    text: text.into()
                })
                .await
                .unwrap(),
            IpcResponse::Error { .. }
        ));
    }
    let steer = IpcRequest::UplinkSteer {
        job_ref,
        text: "finish".into(),
    };
    assert_eq!(
        client.request(steer.clone()).await.unwrap(),
        IpcResponse::Steered(SteerReceipt {
            job_ref,
            delivery: SteerDelivery::Forwarded
        })
    );
    drop(
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            panels.wait_for(|p| p.active_jobs == 0 && p.uplink_progress.is_none()),
        )
        .await
        .unwrap()
        .unwrap(),
    );
    let IpcResponse::UplinkProgress(page) = client
        .request(progress(page.next_cursor, None))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(page.finished);
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].message, "final");
    assert_eq!(page.next_cursor, 77);
    assert!(matches!(
        client.request(steer).await.unwrap(),
        IpcResponse::Error { .. }
    ));
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

mod passive_watch {
    use super::*;
    use deskdive::{
        daemon::watch::Watcher,
        desktop::{DesktopBackend, FakeDesktop, MonitorInfo, Rect},
        models::{decider::Decision, *},
    };
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    #[derive(Default)]
    struct Conditions {
        calls: AtomicUsize,
        stalled: std::sync::Mutex<Option<tokio_util::sync::CancellationToken>>,
    }
    impl Decider for Conditions {
        fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
            unreachable!()
        }
        fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
            unreachable!()
        }
        fn risk_escalation(&self, _: Ctx, _: RiskInput) -> Decision<RiskEscalation> {
            unreachable!()
        }
        fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
            unreachable!()
        }
        fn assess_condition(&self, ctx: Ctx, input: ConditionInput) -> Decision<ConditionVerdict> {
            assert_eq!(ctx.execution_mode, ExecutionMode::Guide);
            assert_eq!(input.condition, "ready?");
            if ctx.budget.as_ref().is_some_and(BudgetGuard::exceeded) {
                return Box::pin(async { Err(ModelError::Unavailable("budget exhausted".into())) });
            }
            self.calls.fetch_add(1, Ordering::Relaxed);
            if input.frame.get_pixel(0, 0)[0] == 127 {
                *self.stalled.lock().unwrap() = Some(ctx.cancellation_token);
                return Box::pin(std::future::pending());
            }
            Box::pin(async move {
                Ok(if input.frame.get_pixel(0, 0)[0] == 255 {
                    ConditionVerdict::Match {
                        reason: "ready".into(),
                    }
                } else {
                    ConditionVerdict::NoMatch {
                        reason: "loading".into(),
                    }
                })
            })
        }
    }

    fn config(kind: &str) -> AppConfig {
        AppConfig::from_toml_str(&format!(
            r#"
            version=1
            [watch]
            enabled=true
            interval_ms=20
            condition="ready?"
            [routing]
            decide="observer"
            [providers.observer]
            kind="{kind}"
            model="gpt-4o"
        "#
        ))
        .unwrap()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        server: DaemonServer,
        desktop: Arc<FakeDesktop>,
        overlay: Arc<FakeOverlay>,
        decider: Arc<Conditions>,
        panels: watch::Receiver<QuickPanel>,
        task: tokio::task::JoinHandle<()>,
    }
    impl Fixture {
        async fn start(app: AppConfig, meter: SessionMeter) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let overlay = Arc::new(FakeOverlay::new());
            let desktop = Arc::new(
                FakeDesktop::with_monitors(vec![MonitorInfo {
                    id: "primary".into(),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 64,
                        height: 48,
                    },
                    scale_factor: 1.,
                    primary: true,
                    work_area: None,
                }])
                .unwrap(),
            );
            let decider = Arc::new(Conditions::default());
            let (tx, panels) = watch::channel(QuickPanel::default());
            let plan = RoutePlan::resolve(&app, &Catalog::builtin()).unwrap();
            let control = deskdive::control::start_control(
                support::config(),
                desktop.clone(),
                overlay.clone(),
                None,
                routing::build_models(&Default::default()).unwrap(),
            )
            .await
            .unwrap();
            let server = DaemonServer::new_with_options(
                control,
                overlay.clone(),
                dir.path().join("config.toml"),
                &app,
                Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
                None,
                Some(Arc::new(Tray(tx))),
                None,
                Some(desktop.clone()),
            )
            .unwrap()
            .with_watcher(Watcher::new(
                &app,
                plan.decide,
                meter,
                decider.clone(),
                desktop.clone(),
                overlay.clone(),
            ));
            let task = server.run_background();
            Self {
                _dir: dir,
                server,
                desktop,
                overlay,
                decider,
                panels,
                task,
            }
        }
        async fn wait(&mut self, state: WatchState, calls: u64) -> DaemonStatus {
            let panel = tokio::time::timeout(
                Duration::from_secs(3),
                self.panels
                    .wait_for(|p| p.watch.state == state && p.watch.calls_used == calls),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            let IpcResponse::Status(status) = self.server.request(IpcRequest::Status).await else {
                panic!()
            };
            assert_eq!(status.watch, panel.watch);
            assert!(status.grant_owner.is_none());
            status
        }
        async fn close(self) {
            self.server.cancellation_token().cancel();
            tokio::time::timeout(Duration::from_secs(2), self.task)
                .await
                .unwrap()
                .unwrap();
            assert!(!self.overlay.is_hidden());
            assert!(self.desktop.recorded().is_empty());
        }
    }
    #[tokio::test]
    async fn changed_pixels_trigger_one_assessment_without_publishing_or_resuming() {
        let mut f = Fixture::start(config("ollama"), SessionMeter::new(None)).await;
        let first = f.desktop.observe(Default::default()).await.unwrap();
        f.wait(WatchState::Watching, 1).await;
        assert_eq!(
            f.server.request(IpcRequest::Pause).await,
            IpcResponse::Accepted
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 1);
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([255; 4])))
            .unwrap();
        let status = f.wait(WatchState::Matched, 2).await;
        assert!(status.watch.last_match_ms.is_some());
        assert_eq!(
            status.session.state,
            deskdive::control::SessionState::Paused
        );
        assert_eq!(f.desktop.observation_metadata().len(), 1);
        assert_eq!(
            f.desktop
                .observe(Default::default())
                .await
                .unwrap()
                .observation_id,
            first.observation_id + 1
        );
        f.close().await;
    }
    #[tokio::test]
    async fn closing_the_daemon_cancels_an_inflight_watch_without_waiting_for_its_deadline() {
        let mut f = Fixture::start(config("ollama"), SessionMeter::new(None)).await;
        f.wait(WatchState::Watching, 1).await;
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([127; 4])))
            .unwrap();
        let token = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(token) = f.decider.stalled.lock().unwrap().take() {
                    break token;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let control = f.server.control().clone();
        let _lease = control
            .acquire_grant(GrantOwner::Cli, None)
            .await
            .unwrap()
            .unwrap();
        let epoch = control.status().await.unwrap().execution_epoch;
        f.close().await;
        assert!(token.is_cancelled());
        let status = control.status().await.unwrap();
        assert!(status.grant_owner.is_none());
        assert_ne!(status.execution_epoch, epoch);
    }

    #[tokio::test]
    async fn verified_free_local_assessments_match_with_a_zero_spending_limit() {
        let mut app = config("ollama");
        app.control.max_session_micro_usd = Some(0);
        let meter = SessionMeter::new(app.control.max_session_micro_usd);
        let mut f = Fixture::start(app, meter).await;
        f.wait(WatchState::Watching, 1).await;
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([255; 4])))
            .unwrap();
        let status = f.wait(WatchState::Matched, 2).await;
        assert!(status.watch.note.is_none());
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 2);
        f.close().await;
    }

    #[tokio::test]
    async fn remote_assessments_require_opt_in_a_call_limit_and_a_live_budget() {
        let mut app = config("openai");
        let mut f = Fixture::start(app.clone(), SessionMeter::new(None)).await;
        f.wait(WatchState::LocalOnly, 0).await;
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 0);
        f.close().await;
        app.watch.allow_remote = true;
        let mut f = Fixture::start(app.clone(), SessionMeter::new(None)).await;
        f.wait(WatchState::Unavailable, 0).await;
        f.close().await;
        app.watch.max_calls = Some(1);
        let meter = SessionMeter::new(Some(1));
        meter.record_micro_usd(1);
        let mut f = Fixture::start(app.clone(), meter).await;
        f.wait(WatchState::Unavailable, 0).await;
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 0);
        f.close().await;
        let mut f = Fixture::start(app, SessionMeter::new(Some(10))).await;
        f.wait(WatchState::Unavailable, 1).await;
        f.desktop
            .set_frame(image::RgbaImage::from_pixel(64, 48, image::Rgba([255; 4])))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(f.decider.calls.load(Ordering::Relaxed), 1);
        f.close().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_timed_out_steer_reports_uncertain_delivery_and_closes_the_partial_stream() {
    use deskdive::config::{UplinkConfig, UplinkKind};
    use std::time::Duration;
    let (dir, _) = uplink_tests::wire::agent(
        UplinkKind::LocalStream,
        r#"
import time
req=read()
send(type="progress",job_ref=req["job_ref"],message="ready")
time.sleep(30)
"#,
    );
    let mut app = AppConfig::default();
    app.uplinks.insert(
        "agent".into(),
        UplinkConfig {
            enabled: true,
            kind: UplinkKind::LocalStream,
            executable: "python3".into(),
            argv: vec![dir.path().join("stdio fixture.py").display().to_string()],
        },
    );
    let server = DaemonServer::new(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &app,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let IpcResponse::Prompted(PromptReceipt { job_ref }) = server
        .request(IpcRequest::UplinkPrompt {
            name: "agent".into(),
            text: "go".into(),
        })
        .await
    else {
        panic!()
    };
    let progress = IpcRequest::UplinkProgress {
        job_ref,
        after_seq: 0,
        limit: None,
    };
    tokio::time::timeout(Duration::from_secs(4),async {
        while !matches!(server.request(progress.clone()).await, IpcResponse::UplinkProgress(p) if !p.entries.is_empty()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    // The child is alive but no longer drains its pipe.
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let result = server
        .request(IpcRequest::UplinkSteer {
            job_ref,
            text: "x".repeat(900_000),
        })
        .await;
    assert!(
        matches!(result, IpcResponse::Error {ref code, ref message} if code == "steer_timeout" && message.contains("unknown")),
        "{result:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(6),
        "only one five-second write attempt"
    );
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !matches!(server.request(progress.clone()).await, IpcResponse::UplinkProgress(p) if p.finished) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
}

#[tokio::test]
async fn visible_hud_without_capture_exclusion_cannot_offer_frame_tap() {
    use deskdive::{control::start_control, desktop::*, models::routing::build_models};
    use futures::{future::BoxFuture, stream::BoxStream};
    use tokio_util::sync::CancellationToken;

    struct CaptureOnly(FakeDesktop);
    impl DesktopBackend for CaptureOnly {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                capture_exclusion: false,
                input_injection: false,
                ..self.0.capabilities()
            }
        }
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.0.observe(request)
        }
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.0.events()
        }
        fn apply(
            &self,
            _: u64,
            _: Primitive,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            unreachable!()
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.0.release_all_inputs()
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut app = AppConfig::default();
    app.frame_tap.enabled = true;
    let hud = Arc::new(FakeOverlay::new());
    let control = start_control(
        (&app).into(),
        Arc::new(CaptureOnly(FakeDesktop::new())),
        hud.clone(),
        None,
        build_models(&Default::default()).unwrap(),
    )
    .await
    .unwrap();
    let server = DaemonServer::new(
        control,
        hud,
        dir.path().join("config.toml"),
        &app,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let IpcResponse::Status(status) = server.request(IpcRequest::StatusCurrent).await else {
        panic!()
    };
    let supervision = status.session.supervision.unwrap();
    assert!(supervision.hud_visible);
    assert_eq!(
        serde_json::to_value(supervision).unwrap()["frame_tap"],
        "unavailable"
    );
}

#[tokio::test]
async fn status_reports_live_voice_device_recovery_and_degraded_states() {
    use deskdive::audio::{AudioBackend, AudioError, MockAudio, Pcm, VoiceDeviceState};
    use futures::{future::BoxFuture, stream::BoxStream};
    use std::sync::Mutex;

    struct StatefulAudio {
        inner: MockAudio,
        state: Arc<Mutex<VoiceDeviceState>>,
    }

    impl AudioBackend for StatefulAudio {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.inner.capture_16k()
        }
        fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            self.inner.play_24k(pcm)
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            self.inner.flush_playback()
        }
        fn is_playing(&self) -> bool {
            self.inner.is_playing()
        }
        fn voice_device_state(&self) -> VoiceDeviceState {
            self.state.lock().unwrap().clone()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(Mutex::new(VoiceDeviceState::Healthy));
    let audio = Arc::new(StatefulAudio {
        inner: MockAudio::new(),
        state: state.clone(),
    });
    let server = DaemonServer::new(
        Arc::new(support::Harness::default()).start().await,
        Arc::new(FakeOverlay::new()),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap()
    .with_voice_device(audio);

    for expected in [
        VoiceDeviceState::Recovering { attempt: 2 },
        VoiceDeviceState::Degraded {
            reason: "endpoint lost".into(),
        },
    ] {
        *state.lock().unwrap() = expected.clone();
        let IpcResponse::Status(status) = server.request(IpcRequest::Status).await else {
            panic!("expected status response");
        };
        assert_eq!(status.voice_device, expected);
    }
}

#[cfg(unix)]
mod v05_ipc {
    use super::*;
    use deskdive::{
        control::{
            ControlStatus, InterventionKind, PauseCause, ProposalOrigin, RefusalCode, SessionState,
        },
        host::{
            ActRequest, ClientId, ExternalAction, ExternalReply, ExternalRequest, HostError,
            IpcHost, ObserveResult, RequestId, RequestState, SubmissionOutcome,
        },
        session_events::{SessionEvent, SessionFact},
        surface::{ConnectionBinding, ConnectionScope, local::LocalListener},
    };
    use std::{sync::atomic::Ordering, time::Duration};
    use tokio::{io::AsyncReadExt, net::UnixStream, task::JoinHandle, time::timeout};

    struct Fixture {
        _dir: tempfile::TempDir,
        server: DaemonServer,
        io: Arc<support::Harness>,
        ipc: LocalIpcClient,
        listener: JoinHandle<std::io::Result<()>>,
    }

    impl Fixture {
        async fn start(app: &AppConfig) -> Self {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let io = Arc::new(support::Harness::default());
            let control = io.start_with_config(app.into()).await;
            let server = DaemonServer::new(
                control,
                Arc::new(FakeOverlay::new()),
                dir.path().join("config.toml"),
                app,
                JsonlLedger::new(dir.path().join("ledger")).unwrap(),
            )
            .unwrap();
            let ipc = LocalIpcClient::new(dir.path().join("run/daemon.sock"))
                .with_timeout(Duration::from_secs(3));
            let listener = spawn_ipc_server(ipc.endpoint(), server.clone()).unwrap();
            Self {
                _dir: dir,
                server,
                io,
                ipc,
                listener,
            }
        }

        async fn request(&self, nonce: uuid::Uuid, request: ExternalRequest) -> IpcResponse {
            self.ipc
                .request(IpcRequest::External(ExternalIpcRequest { nonce, request }))
                .await
                .unwrap()
        }

        async fn external(&self, request: ExternalRequest) -> ExternalReply {
            let response = self.request(self.server.instance().nonce, request).await;
            let IpcResponse::External(reply) = response else {
                panic!("expected external reply: {response:?}");
            };
            reply
        }

        async fn register(&self) -> ClientId {
            let ExternalReply::Registered(caps) =
                self.external(ExternalRequest::RegisterClient).await
            else {
                panic!("expected client registration");
            };
            assert!(caps.operations.external_turn && caps.operations.get_result);
            caps.client_scope
        }

        async fn begin(&self, client: ClientId) -> ProposalOrigin {
            let reply = self
                .external(ExternalRequest::BeginTurn {
                    client,
                    request_id: RequestId(1),
                })
                .await;
            let ExternalReply::Result(RequestState::Begun(origin)) = reply else {
                panic!("expected external turn: {reply:?}");
            };
            origin
        }

        async fn status(&self) -> ControlStatus {
            let IpcResponse::Status(status) =
                self.ipc.request(IpcRequest::StatusCurrent).await.unwrap()
            else {
                panic!("expected IPC status");
            };
            status.session
        }

        async fn get_result(&self, client: ClientId, id: u64) -> RequestState {
            let ExternalReply::Result(result) = self
                .external(ExternalRequest::GetResult {
                    client,
                    request_id: RequestId(id),
                })
                .await
            else {
                panic!("expected retained request state");
            };
            result
        }

        async fn finish(&self, client: ClientId, turn_id: u64, id: u64) {
            assert_eq!(
                self.external(ExternalRequest::Finish {
                    client,
                    request_id: RequestId(id),
                    turn_id
                })
                .await,
                ExternalReply::Result(RequestState::Completed)
            );
        }

        async fn events(&self, after: u64) -> Vec<SessionEvent> {
            let IpcResponse::SessionEvents(events) = self
                .ipc
                .request(IpcRequest::ReadSessionEvents { after })
                .await
                .unwrap()
            else {
                panic!("expected event stream page");
            };
            events
        }

        async fn close(self) {
            self.server.cancellation_token().cancel();
            timeout(Duration::from_secs(3), self.listener)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn stale_daemon_nonce_is_rejected_before_external_routing() {
        let f = Fixture::start(&AppConfig::default()).await;
        let client = f.register().await;
        let before = f.status().await;
        let stale = uuid::Uuid::nil();
        assert_ne!(stale, f.server.instance().nonce);
        let begin = ExternalRequest::BeginTurn {
            client,
            request_id: RequestId(1),
        };
        assert!(
            matches!(f.request(stale, begin.clone()).await, IpcResponse::Error { code, .. } if code == "protocol_mismatch")
        );
        assert_eq!(
            f.get_result(client, 1).await,
            RequestState::Refused(RefusalCode::ResultUnavailable)
        );
        assert_eq!(f.status().await, before);

        let origin = f.begin(client).await;
        let working = f.status().await;
        assert!(working.supervision.as_ref().unwrap().external_working);
        assert_eq!(working.grant_owner, None);
        assert_eq!(
            f.get_result(client, 1).await,
            RequestState::Begun(origin.clone())
        );
        assert!(
            matches!(f.request(stale, ExternalRequest::RetireClient { client }).await, IpcResponse::Error { code, .. } if code == "protocol_mismatch")
        );
        assert_eq!(
            f.get_result(client, 1).await,
            RequestState::Begun(origin.clone())
        );
        assert_eq!(f.status().await, working);
        assert_eq!(f.io.captures.load(Ordering::Relaxed), 0);
        assert_eq!(f.server.host().jpeg_encodes(), 0);
        f.finish(client, origin.turn_id, 2).await;
        f.close().await;
    }

    #[tokio::test]
    async fn inactive_short_lived_companion_disappears_from_status() {
        use deskdive::host::CompanionSignal;
        let mut app = AppConfig::default();
        app.companion.enabled = true;
        let fixture = Fixture::start(&app).await;
        let client = fixture.register().await;
        let request = ExternalRequest::Companion {
            client,
            sequence: 1,
            signal: CompanionSignal::RequestStatus,
        };
        assert!(matches!(
            fixture.external(request.clone()).await,
            ExternalReply::Status(_)
        ));
        assert!(
            fixture
                .status()
                .await
                .supervision
                .unwrap()
                .companion_connected
        );
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(15 * 60 + 1)).await;
        tokio::time::resume();
        assert!(
            !fixture
                .status()
                .await
                .supervision
                .unwrap()
                .companion_connected
        );
        assert!(matches!(
            fixture
                .request(fixture.server.instance().nonce, request)
                .await,
            IpcResponse::Error { .. }
        ));
        fixture.close().await;
    }

    #[tokio::test]
    async fn persistent_controller_loss_revokes_review_but_short_lived_ipc_keeps_it() {
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::StepConfirm;
        for (persistent, explicit) in [(false, true), (true, true), (true, false)] {
            let f = Fixture::start(&app).await;
            let ordinary = f.register().await;
            let (client, connection) = if persistent {
                let endpoint =
                    LocalListener::endpoint(f.ipc.endpoint(), ConnectionScope::Controller);
                let (binding, stream) = timeout(Duration::from_secs(3), async {
                    let mut stream = UnixStream::connect(&endpoint).await.unwrap();
                    let len = stream.read_u32().await.unwrap() as usize;
                    assert!((1..=deskdive::surface::frame::MAX_METADATA_BYTES).contains(&len));
                    let mut bytes = vec![0; len];
                    stream.read_exact(&mut bytes).await.unwrap();
                    let binding: ConnectionBinding = rmp_serde::from_slice(&bytes).unwrap();
                    (binding, stream)
                })
                .await
                .unwrap();
                assert_eq!(binding.scope, ConnectionScope::Controller);
                assert_eq!(binding.session_id, f.status().await.session_id);
                assert_ne!(binding.registration_id, ordinary);
                (binding.registration_id, Some(stream))
            } else {
                (ordinary, None)
            };

            let turn = if explicit {
                let origin = f.begin(client).await;
                let working = f.status().await;
                assert!(working.supervision.as_ref().unwrap().external_working);
                assert_eq!(working.grant_owner, None);
                assert_eq!(
                    f.get_result(client, 1).await,
                    RequestState::Begun(origin.clone())
                );
                origin.turn_id
            } else {
                0
            };
            let reply = f
                .external(ExternalRequest::Observe {
                    client,
                    include_image: true,
                    monitor_id: None,
                    roi: None,
                    max_size: None,
                    since_observation_id: None,
                })
                .await;
            let ExternalReply::Image {
                viewport,
                result: ObserveResult::Full(_),
            } = reply
            else {
                panic!("expected synthetic image observation: {reply:?}");
            };
            let reply = f
                .external(ExternalRequest::Act {
                    client,
                    request_id: RequestId(2),
                    action: ActRequest {
                        observation: viewport.source,
                        coordinates: Default::default(),
                        action: ExternalAction::Update(point_move()),
                        options: Default::default(),
                    },
                })
                .await;
            let ExternalReply::Result(RequestState::Submitted(ref submitted)) = reply else {
                panic!("expected pending review: {reply:?}");
            };
            let SubmissionOutcome::Reviewing(review_id) = submitted.outcome else {
                panic!("expected pending review: {submitted:?}");
            };
            let reviewing = f.status().await;
            assert_eq!(reviewing.state, SessionState::Reviewing);
            assert_eq!(reviewing.review_id, Some(review_id.0));
            assert_eq!(reviewing.grant_owner, Some(GrantOwner::Mcp));
            assert_eq!(
                f.get_result(client, 2).await,
                RequestState::Submitted(submitted.clone())
            );
            assert!(f.io.applied.lock().unwrap().is_empty());

            if persistent {
                // Only the liveness connection is dropped here. All the ordinary
                // request-response exchanges have already ended.
                f.io.trace.lock().unwrap().clear();
                drop(connection);
                let paused = timeout(Duration::from_secs(3), async {
                    loop {
                        let state = f.status().await;
                        if state.state == SessionState::Paused && state.grant_owner.is_none() {
                            break state;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(paused.pause_cause, Some(PauseCause::ExternalInput));
                assert_ne!(paused.execution_epoch, reviewing.execution_epoch);
                assert!(!paused.supervision.as_ref().unwrap().external_working);
                assert!(paused.review_id.is_none());
                assert_eq!(
                    f.get_result(client, 2).await,
                    RequestState::Refused(RefusalCode::ResultUnavailable)
                );
                assert!(f.io.applied.lock().unwrap().is_empty());
                assert!(f.io.trace.lock().unwrap().contains(&"release"));
                assert_eq!(
                    f.ipc.request(IpcRequest::Resume).await.unwrap(),
                    IpcResponse::Accepted
                );
                let next = f.begin(ordinary).await;
                assert!(next.turn_id > turn);
                f.finish(ordinary, next.turn_id, 2).await;
            } else {
                // The initiating request connection is gone. Only a local review
                // decision can settle the pending action.
                let mut outcomes = f.server.control().review_outcomes();
                f.io.confirm(review_id.0);
                let (id, result) = timeout(Duration::from_secs(3), outcomes.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(id, review_id.0);
                assert!(result.is_ok(), "{result:?}");
                let settled = f.get_result(client, 2).await;
                assert!(
                    matches!(settled, RequestState::Submitted(ref reply) if matches!(reply.outcome, SubmissionOutcome::Applied { .. })),
                    "{settled:?}"
                );
                assert_eq!(f.io.applied.lock().unwrap().len(), 1);
                assert_eq!(f.status().await.grant_owner, None);
                f.finish(client, turn, 3).await;
                assert_eq!(
                    f.external(ExternalRequest::RetireClient { client }).await,
                    ExternalReply::Acknowledged
                );
                assert_eq!(
                    f.get_result(client, 1).await,
                    RequestState::Refused(RefusalCode::ResultUnavailable)
                );
            }
            f.close().await;
        }
    }

    #[tokio::test]
    async fn read_session_events_is_opt_in_and_cursor_reads_are_passive() {
        for enabled in [false, true] {
            let mut app = AppConfig::default();
            app.session_events.enabled = enabled;
            let f = Fixture::start(&app).await;
            let initial = f.status().await;
            assert!(f.events(0).await.is_empty());
            assert_eq!(
                f.ipc.request(IpcRequest::Pause).await.unwrap(),
                IpcResponse::Accepted
            );
            let paused = f.events(0).await;
            assert_eq!(f.status().await.state, SessionState::Paused);
            assert_eq!(
                f.ipc.request(IpcRequest::Resume).await.unwrap(),
                IpcResponse::Accepted
            );
            let before_read = f.status().await;
            let all = f.events(0).await;
            if enabled {
                let pause_id = paused
                    .iter()
                    .find_map(|event| match event.fact {
                        SessionFact::Intervention {
                            kind: InterventionKind::Paused { pause_id, .. },
                            ..
                        } => Some(pause_id),
                        _ => None,
                    })
                    .expect("pause event");
                let cursor = paused.last().unwrap().stamp.sequence;
                let resumed = f.events(cursor).await;
                assert!(resumed.iter().any(|event| matches!(event.fact, SessionFact::SessionResumed { pause_id: id, resume_observation: None } if id == pause_id)));
                assert_eq!(all, [paused, resumed].concat());
                for (index, event) in all.iter().enumerate() {
                    assert_eq!(event.stamp.schema, 1);
                    assert_eq!(event.stamp.sequence, index as u64 + 1);
                    assert_eq!(event.session_id, initial.session_id);
                    assert_eq!(event.stamp.instance_id, all[0].stamp.instance_id);
                }
                assert!(
                    f.events(all.last().unwrap().stamp.sequence)
                        .await
                        .is_empty()
                );
            } else {
                assert!(paused.is_empty() && all.is_empty());
            }
            assert!(f.events(u64::MAX).await.is_empty());
            assert_eq!(f.status().await, before_read);
            assert_eq!(f.io.captures.load(Ordering::Relaxed), 0);
            assert!(f.io.applied.lock().unwrap().is_empty());
            f.close().await;
        }
    }

    #[tokio::test]
    async fn legacy_ipc_timeout_remains_fifteen_seconds_without_mutation_retry() {
        use deskdive::daemon::ipc::{IPC_CLIENT_TIMEOUT, IpcWireRequest};
        use std::io::ErrorKind;

        assert_eq!(IPC_CLIENT_TIMEOUT, Duration::from_secs(15));
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = dir.path().join("legacy.sock");
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        let host = IpcHost::new(Arc::new(LocalIpcClient::new(endpoint)));
        let call = tokio::spawn(async move { host.command(IpcRequest::Pause).await });
        let (mut stream, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut bytes = vec![0; stream.read_u32().await.unwrap() as usize];
        stream.read_exact(&mut bytes).await.unwrap();
        let wire: IpcWireRequest = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(wire.protocol_version, 2);
        assert_eq!(wire.request, IpcRequest::Pause);

        // Advance a stalled reply on the real local transport without waiting
        // fifteen seconds of wall clock time.
        tokio::time::pause();
        let stalled_at = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(14)).await;
        tokio::task::yield_now().await;
        assert!(!call.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        let result = call.await.unwrap();
        assert!(stalled_at.elapsed() <= Duration::from_millis(15_050));
        assert!(
            matches!(result, Err(HostError::Unavailable(ref message)) if message.contains("timed out") && message.contains("Outcome unknown")),
            "{result:?}"
        );
        tokio::time::resume();
        let mut byte = [0];
        match timeout(Duration::from_secs(1), stream.read(&mut byte))
            .await
            .unwrap()
        {
            Ok(0) => {}
            Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
            result => panic!("expected closed request connection: {result:?}"),
        }
        assert!(
            timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn legacy_daemon_rejects_semantic_only_without_any_image_fallback() {
    use deskdive::{
        host::{ExternalRequest, IpcHost},
        mcp::Dispatcher,
    };
    use serde_json::json;
    use std::{io, sync::Mutex};

    struct LegacyIpc {
        requests: Mutex<Vec<IpcRequest>>,
        status: DaemonStatus,
        closes: bool,
    }
    impl DaemonIpc for LegacyIpc {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
            self.requests.lock().unwrap().push(request.clone());
            Box::pin(async move {
                match request {
                    IpcRequest::StatusCurrent => Ok(IpcResponse::Status(self.status.clone())),
                    IpcRequest::External(ExternalIpcRequest {
                        request: ExternalRequest::RegisterClient,
                        ..
                    }) => {
                        if self.closes {
                            Err(io::ErrorKind::UnexpectedEof.into())
                        } else {
                            Ok(IpcResponse::Error {
                                code: "unknown_variant".into(),
                                message: "unknown request".into(),
                            })
                        }
                    }
                    _ => panic!("unexpected request for semantic-only observation: {request:?}"),
                }
            })
        }
    }

    let nonce = uuid::Uuid::new_v4();
    for closes in [false, true] {
        let ipc = Arc::new(LegacyIpc {
            requests: Mutex::new(vec![]),
            status: serde_json::from_value(json!({
                "session":{"state":"ready","session_id":"legacy","generation_id":1,"next_seq":1,"scene_revision":0},
                "instance":{"pid":1,"protocol_version":2,"nonce":nonce}
            })).unwrap(),
            closes,
        });
        let host = IpcHost::new(ipc.clone());
        let dispatcher = Dispatcher::new(&host);
        let response = dispatcher.dispatch(json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"desktop_observe","arguments":{"include_image":false,"max_size":[64,48]}}
        })).await.unwrap();
        assert_eq!(response["error"]["code"], -32602);
        assert!(ipc.requests.lock().unwrap().is_empty());
        for id in [2, 3] {
            let response = dispatcher
                .dispatch(json!({
                    "jsonrpc":"2.0","id":id,"method":"tools/call",
                    "params":{"name":"desktop_observe","arguments":{"include_image":false}}
                }))
                .await
                .unwrap();
            assert_eq!(response["error"]["code"], -32000);
            assert!(
                response["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("semantic_only")
            );
            assert!(response.get("result").is_none());
        }
        dispatcher.retire().await;
        assert_eq!(
            *ipc.requests.lock().unwrap(),
            [
                IpcRequest::StatusCurrent,
                IpcRequest::External(ExternalIpcRequest {
                    nonce,
                    request: ExternalRequest::RegisterClient
                }),
            ]
        );
    }
}

#[tokio::test]
async fn resident_daemon_stays_alive_on_stop_and_resumes_for_local_operator() {
    use deskdive::control::{Action, SessionState, Update};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::time::timeout;

    struct ServerIpc(DaemonServer);
    impl DaemonIpc for ServerIpc {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            let server = self.0.clone();
            Box::pin(async move { Ok(server.request(request).await) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let server = resident(dir.path()).await;
    let background = server.run_background();
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let mcp = tokio::spawn(deskdive::mcp::serve_rw_over_ipc(
        Arc::new(ServerIpc(server.clone())),
        BufReader::new(srv_r),
        srv_w,
    ));
    let mut lines = BufReader::new(cli_r).lines();
    let rpc = |id: u64, name: &str| {
        format!(
            "{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{}}})
        )
    };

    cli_w
        .write_all(rpc(1, "session_stop").as_bytes())
        .await
        .unwrap();
    let reply: serde_json::Value = serde_json::from_str(
        &timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reply["result"]["structuredContent"]["state"], "terminated");

    // Resident daemon must stay alive and keep its cancellation token uncancelled.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!server.cancellation_token().is_cancelled());
    assert!(!background.is_finished() && !mcp.is_finished());

    // Attached MCP session_resume remains a read-only blocked check.
    cli_w
        .write_all(rpc(2, "session_resume").as_bytes())
        .await
        .unwrap();
    let reply: serde_json::Value = serde_json::from_str(
        &timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reply["error"]["code"], -32001);
    assert_eq!(reply["error"]["data"]["state"], "terminated");
    assert_eq!(
        server.control().status().await.unwrap().state,
        SessionState::Terminated
    );

    // Local operator can explicitly resume the stopped resident daemon.
    assert_eq!(
        server.request(IpcRequest::Resume).await,
        IpcResponse::Accepted
    );
    let status = server.control().status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(matches!(
        server
            .request(IpcRequest::Submit {
                envelope: support::envelope(&status),
                owner: Some(GrantOwner::Mcp),
                update: Update::Ready(Action::Text("after-resume".into())),
            })
            .await,
        IpcResponse::Submitted(deskdive::host::SubmissionOutcome::Applied { .. })
    ));

    cli_w.shutdown().await.unwrap();
    drop((cli_w, lines));
    timeout(Duration::from_secs(2), mcp)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.cancellation_token().cancel();
    timeout(Duration::from_secs(2), background)
        .await
        .unwrap()
        .unwrap();
}
