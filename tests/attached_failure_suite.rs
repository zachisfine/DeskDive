use deskdive::{
    control::CommandOutcome,
    daemon::{DaemonIpc, IpcRequest, IpcResponse},
    host::IpcHost,
};
use futures::future::BoxFuture;
use std::{
    io,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

struct Peer {
    nonce: Uuid,
    reports: bool,
    failure: Option<io::ErrorKind>,
    prompts: Mutex<Vec<IpcRequest>>,
}

impl DaemonIpc for Peer {
    fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
        Box::pin(async move {
            if matches!(request, IpcRequest::StatusCurrent) {
                return Ok(IpcResponse::Status(serde_json::from_value(serde_json::json!({
                    "session": {"state":"ready","session_id":"test","generation_id":1,"scene_revision":0,"next_seq":1},
                    "instance": {"pid":1,"nonce":self.nonce,"protocol_version":2},
                    "prompt_report":self.reports
                })).unwrap()));
            }
            self.prompts.lock().unwrap().push(request);
            match self.failure {
                Some(kind) => Err(kind.into()),
                None => Ok(IpcResponse::CommandOutcome(CommandOutcome::Completed)),
            }
        })
    }
}

#[tokio::test]
async fn legacy_and_uncertain_replies_never_replay() {
    for failure in [
        None,
        Some(io::ErrorKind::TimedOut),
        Some(io::ErrorKind::UnexpectedEof),
    ] {
        let peer = Arc::new(Peer {
            nonce: Uuid::new_v4(),
            reports: failure.is_some(),
            failure,
            prompts: Mutex::default(),
        });
        let host = IpcHost::attach(peer.clone()).await.unwrap().unwrap();
        let result = host.prompt("test".into()).await;
        let sent = peer.prompts.lock().unwrap();
        if failure.is_some() {
            assert!(result.unwrap_err().to_string().contains("unknown"));
            assert!(
                matches!(&sent[..], [IpcRequest::PromptWithReport { nonce, .. }] if *nonce == peer.nonce)
            );
        } else {
            assert_eq!(result.unwrap(), (Some(CommandOutcome::Completed), None));
            assert!(matches!(&sent[..], [IpcRequest::Prompt { .. }]));
        }
    }
}

#[cfg(unix)]
#[path = "control_support.rs"]
pub mod support;

#[cfg(unix)]
mod resident {
    use super::*;
    use deskdive::{
        audio::{AudioBackend, AudioError},
        config::{AppConfig, EnvFileStore},
        control::{self, SessionState},
        daemon::{DaemonServer, LocalIpcClient, default_ipc_endpoint, spawn_ipc_server},
        host::Host,
        logging::{self, LogFormat, LogOverrides, LoggingSettings, ProcessRole},
        models::{Pcm, routing::build_models_for_app},
        overlay::FakeOverlay,
        telemetry::JsonlLedger,
    };
    use futures::stream::{self, BoxStream};
    use std::{path::Path, process::Stdio, time::Duration};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        sync::Notify,
        time::timeout,
    };

    #[derive(Default)]
    struct Mic(Arc<Notify>);

    impl AudioBackend for Mic {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            let fail = self.0.clone();
            Box::pin(stream::once(async move {
                fail.notified().await;
                Err(AudioError::Capture("PRIVATE_MIC_DEVICE".into()))
            }))
        }
        fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            Box::pin(async { Ok(()) })
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            Box::pin(async { Ok(()) })
        }
        fn is_playing(&self) -> bool {
            false
        }
    }

    async fn resident(
        root: &Path,
        listener: &TcpListener,
        mic: Arc<Mic>,
        io: Arc<support::Harness>,
    ) -> DaemonServer {
        let app = AppConfig::from_toml_str(&format!(
            r#"
version=1
[routing]
brain="chat"
speech="disabled"
[providers.chat]
kind="openai-compat"
model="test-model"
endpoint="http://{}/PRIVATE_ENDPOINT/v1"
[ui]
locale="en"
"#,
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let mut models = build_models_for_app(&app, &EnvFileStore::new(root.join("env"))).unwrap();
        models.capabilities.speech_input = true;
        models.speech = io.clone();
        let owner = control::start_control(support::config(), io.clone(), io, Some(mic), models)
            .await
            .unwrap();
        DaemonServer::new(
            owner,
            Arc::new(FakeOverlay::new()),
            root.join("test.toml"),
            &app,
            JsonlLedger::new(root.join("ledger")).unwrap(),
        )
        .unwrap()
    }

    async fn request(listener: &TcpListener, prompt: &str) -> TcpStream {
        let mut reader = BufReader::new(listener.accept().await.unwrap().0);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                length = Some(n.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains(prompt));
        reader.into_inner()
    }

    async fn http_error_after_failed_recovery(listener: &TcpListener, io: &support::Harness) {
        use std::sync::atomic::Ordering;
        let mut socket = request(listener, "PRIVATE_ACTION").await;
        io.fail_capture.store(true, Ordering::Relaxed);
        for (name, arguments, expected) in [
            ("text", r#"{"text":"once"}"#, "applied_unverified"),
            ("inspect", "{}", "Desktop unavailable: missing monitor"),
        ] {
            let event = serde_json::json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":name,"type":"function",
                "function":{"name":name,"arguments":arguments}
            }]},"finish_reason":"tool_calls"}]});
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n").as_bytes()).await.unwrap();
            drop(socket);
            socket = request(listener, expected).await;
        }
        io.fail_capture.store(false, Ordering::Relaxed);
        socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}").await.unwrap();
    }

    #[tokio::test]
    async fn two_clients_audio_failure_follow_up_and_replacement() {
        const NAME: &str = "resident::two_clients_audio_failure_follow_up_and_replacement";
        if std::env::var_os("DESKDIVE_REPORT_HOME").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("HOME", home.path())
                .env("DESKDIVE_REPORT_HOME", "1")
                .env_remove("RUST_LOG")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        timeout(Duration::from_secs(15), interleave())
            .await
            .unwrap();
    }

    async fn interleave() {
        let root = std::env::home_dir().unwrap();
        let log = root.join("ops.log");
        let hook = std::panic::take_hook();
        let guard = logging::install(
            &LoggingSettings::default(),
            &LogOverrides {
                format: Some(LogFormat::Jsonl),
                file: Some(log.clone()),
                ..Default::default()
            },
            ProcessRole::Daemon,
        )
        .unwrap();
        std::panic::set_hook(hook);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mic = Arc::new(Mic::default());
        let io = Arc::new(support::Harness::default());
        let first = resident(&root, &listener, mic.clone(), io.clone()).await;
        let mut events = first.control().events().await.unwrap();
        let task = spawn_ipc_server(default_ipc_endpoint(), first.clone()).unwrap();
        let transport = Arc::new(LocalIpcClient::connect_default());
        let other = IpcHost::attach(transport.clone()).await.unwrap().unwrap();
        let old = other.daemon_status().await.unwrap();
        assert!(old.prompt_report);
        let nonce = old.instance.unwrap().nonce;
        let cli = |prompt: &str| {
            tokio::process::Command::new(env!("CARGO_BIN_EXE_deskdive"))
                .args([
                    "--log",
                    "debug",
                    "--locale",
                    "en",
                    "run",
                    "--text-only",
                    "--headless",
                    "--prompt",
                    prompt,
                ])
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stderr(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let child = cli("PRIVATE_PROMPT");
        let mut socket = request(&listener, "PRIVATE_PROMPT").await;
        assert_eq!(other.status().await.unwrap().state, SessionState::Running);
        assert!(matches!(
            transport
                .request(IpcRequest::PromptWithReport {
                    nonce,
                    text: "busy".into()
                })
                .await
                .unwrap(),
            IpcResponse::Busy { .. } | IpcResponse::Error { .. }
        ));
        mic.0.notify_one();
        loop {
            if let control::SessionEvent::Error(e) = events.recv().await.unwrap() {
                assert!(e.contains("PRIVATE_MIC_DEVICE"));
                break;
            }
        }
        socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"PRIVATE_BODY\",\"code\":\"PRIVATE_CODE\"}}").await.unwrap();
        drop(socket);
        let output = child.wait_with_output().await.unwrap();
        let errors = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{errors}");
        assert!(
            errors.contains("Paused after runtime error") && errors.contains("HTTP 400"),
            "{errors}"
        );
        assert_eq!(
            errors
                .matches("Logging settings apply to this client")
                .count(),
            1
        );
        assert!(!errors.contains("PRIVATE_") && !errors.contains("you have control"));
        let paused = other.status().await.unwrap();
        assert_eq!(paused.state, SessionState::Paused);
        assert!(paused.error_pause && paused.pause_cause.is_none());
        other.resume().await.unwrap();
        assert!(!other.status().await.unwrap().error_pause);
        let reply = async {
            let mut socket = request(&listener, "PRIVATE_FOLLOWUP").await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n").await.unwrap();
        };
        let (result, ()) = tokio::join!(other.prompt("PRIVATE_FOLLOWUP".into()), reply);
        assert_eq!(result.unwrap(), (Some(CommandOutcome::Completed), None));
        let (result, ()) = tokio::join!(
            other.prompt("PRIVATE_ACTION".into()),
            http_error_after_failed_recovery(&listener, &io)
        );
        let (outcome, failure) = result.unwrap();
        assert_eq!(outcome, Some(CommandOutcome::AppliedUnverified));
        let detail = failure.unwrap();
        assert_eq!(detail.stage, control::FailureStage::Brain);
        assert_eq!(detail.kind, control::FailureKind::Transport);
        assert_eq!(detail.http_status, Some(400));
        other.resume().await.unwrap();
        let child = cli("PRIVATE_ACTION");
        http_error_after_failed_recovery(&listener, &io).await;
        let output = child.wait_with_output().await.unwrap();
        let errors = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{errors}");
        assert!(
            errors.contains("Applied without verification") && errors.contains("HTTP 400"),
            "{errors}"
        );
        assert_eq!(io.applied.lock().unwrap().len(), 2);
        first.cancellation_token().cancel();
        task.await.unwrap().unwrap();
        let next = resident(&root, &listener, Arc::new(Mic::default()), Arc::default()).await;
        assert_ne!(next.instance().nonce, nonce);
        let task = spawn_ipc_server(default_ipc_endpoint(), next.clone()).unwrap();
        assert!(matches!(
            other.prompt("PRIVATE_STALE".into()).await,
            Err(deskdive::host::HostError::ProtocolMismatch(_))
        ));
        let status = next.control().status().await.unwrap();
        assert!(status.grant_owner.is_none() && !status.error_pause);
        assert!(
            timeout(Duration::from_millis(75), listener.accept())
                .await
                .is_err()
        );
        next.cancellation_token().cancel();
        task.await.unwrap().unwrap();
        guard.shutdown();
        let logs = std::fs::read_to_string(log).unwrap();
        assert!(!logs.contains("PRIVATE_") && !logs.contains(&paused.session_id));
        let failed = logs
            .lines()
            .filter(|s| s.contains("command_failed"))
            .collect::<Vec<_>>();
        assert_eq!(failed.len(), 3, "{logs}");
        for line in &failed[1..] {
            let record: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(record["fields"]["stage"], "Brain");
            assert_eq!(record["fields"]["kind"], "Transport");
            assert_eq!(record["fields"]["http_status"], 400);
        }
        let record: serde_json::Value = serde_json::from_str(failed[0]).unwrap();
        assert_eq!(record["target"], "deskdive::control");
        let fields = &record["fields"];
        assert_eq!(fields["http_status"], 400);
        for key in [
            "kind",
            "stage",
            "session_tag",
            "generation",
            "turn",
            "epoch",
            "pause",
        ] {
            assert!(!fields[key].is_null(), "{record}");
        }
    }
}
