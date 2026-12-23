//! Exercise process-global filters and the real worker in fresh processes.
//! No test changes HOME, subscriber state or panic hooks in the parent runner.
use deskdive::{
    config::{AppConfig, UplinkConfig, UplinkKind},
    control::{self, Action, Update},
    daemon::{IpcRequest, IpcResponse},
    desktop::{self, InputKind},
    logging::{self, LogFormat, LogOverrides, LoggingSettings, ProcessRole},
    models::{BrainEvent, BrainInput, SpeechEvent, Target},
};
use serde_json::Value;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::tempdir;

#[path = "control_support.rs"]
pub mod support;

const BIN: &str = env!("CARGO_BIN_EXE_deskdive");
const PRIVATE: &str = "PRIVATE_CANARY";
const CHILD: &str = "DESKDIVE_LOG_CASE";

fn isolated(exe: impl AsRef<std::ffi::OsStr>, home: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("DESKDIVE_DAEMON_BOOTSTRAP")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());
    cmd
}

fn binary(home: &Path) -> Command {
    isolated(BIN, home)
}

fn checked(out: Output) -> Output {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn current() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn probe(name: &str, home: &Path) -> Command {
    let mut command = isolated(std::env::current_exe().unwrap(), home);
    command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name);
    command
}

fn install(level: &str, format: LogFormat, file: Option<PathBuf>, limit: u64) -> logging::Guard {
    let hook = std::panic::take_hook();
    let guard = logging::install(
        &LoggingSettings {
            level: level.into(),
            format,
            max_file_bytes: limit,
            file: None,
        },
        &LogOverrides {
            file,
            ..Default::default()
        },
        ProcessRole::Foreground,
    )
    .unwrap();
    std::panic::set_hook(hook);
    guard
}

fn capture(name: &str, level: &str, env: Option<&str>, run: impl FnOnce()) -> Option<String> {
    if std::env::var(CHILD).as_deref() == Ok(name) {
        let guard = install(level, LogFormat::Jsonl, None, 0);
        run();
        guard.shutdown();
        return None;
    }
    let home = tempdir().unwrap();
    let mut child = probe(name, home.path());
    if let Some(value) = env {
        child.env("RUST_LOG", value);
    }
    let output = checked(child.output().unwrap());
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    let log = String::from_utf8(output.stderr).unwrap();
    for line in log.lines() {
        assert!(serde_json::from_str::<Value>(line).unwrap()["fields"].is_object());
    }
    Some(log)
}

fn records(log: &str) -> Vec<Value> {
    log.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn default_is_warn() {
    assert_eq!(LoggingSettings::default().level, "warn");
    let Some(log) = capture(
        "default_is_warn",
        &LoggingSettings::default().level,
        None,
        || {
            tracing::info!(target:"deskdive::cli","quiet");
            tracing::warn!(target:"deskdive::desktop","visible");
            tracing::error!(target:"deskdive::daemon","failure");
        },
    ) else {
        return;
    };
    assert!(!log.contains("quiet") && log.contains("visible") && log.contains("failure"));
    assert_eq!(records(&log).len(), 2);
}

#[test]
fn domain_aliases_expand() {
    let spec = "off,app=debug,daemon=debug,control=debug,desktop=debug,models=debug,media=debug,ui=debug,data=debug";
    let Some(log) = capture("domain_aliases_expand", spec, None, || {
        macro_rules! send { ($($target:literal),+) => {$(tracing::debug!(target:$target,"alias");)+}; }
        send!(
            "deskdive::cli",
            "deskdive::mcp",
            "deskdive::fluidity",
            "deskdive::control::owner",
            "deskdive::surface",
            "deskdive::models::brain",
            "deskdive::audio",
            "deskdive::overlay",
            "deskdive::telemetry"
        );
        tracing::trace!(target:"deskdive::cli","disabled");
    }) else {
        return;
    };
    assert_eq!(records(&log).len(), 9, "{log}");
    assert!(!log.contains("disabled"));
}

#[test]
fn rust_log_raw_targets() {
    let Some(log) = capture(
        "rust_log_raw_targets",
        "off",
        Some("deskdive::daemon::uplink=debug"),
        || {
            tracing::debug!(target:"deskdive::daemon::uplink","visible");
            tracing::debug!(target:"deskdive::daemon::server","different");
        },
    ) else {
        return;
    };
    assert!(log.contains("visible") && !log.contains("different"));
}

#[test]
fn third_party_trace_is_suppressed() {
    let Some(log) = capture(
        "third_party_trace_is_suppressed",
        "warn",
        Some("trace"),
        || {
            tracing::trace!(target:"reqwest::connect",body=PRIVATE,"wire");
            tracing::error!(target:"deskdive_external",body=PRIVATE,"foreign");
            tracing::trace!(target:"deskdive::models","owned");
        },
    ) else {
        return;
    };
    assert_eq!(records(&log).len(), 1);
    assert!(log.contains("owned") && !log.contains(PRIVATE));
}

fn config(home: &Path, text: &str) -> PathBuf {
    let path = home.join("settings.toml");
    fs::write(&path, format!("version=1\n{text}")).unwrap();
    path
}

#[test]
fn precedence_is_per_setting() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let cfg = config(
        home,
        "[logging]\nlevel='off'\nformat='text'\nfile='logs/base.log' # retained\n",
    );
    let mut cmd = binary(home);
    cmd.arg("--config").arg(&cfg).args([
        "--log",
        "app=debug",
        "--log-format",
        "jsonl",
        "usage",
        "--json",
    ]);
    let out = checked(cmd.output().unwrap());
    assert!(serde_json::from_slice::<Value>(&out.stdout).is_ok());
    let log = home.join("logs/base.log");
    assert_eq!(
        records(&fs::read_to_string(&log).unwrap())[0]["fields"]["message"],
        "logging_started"
    );
    let out = checked(cmd.env("RUST_LOG", "off").output().unwrap());
    assert!(out.stderr.is_empty());
    assert_eq!(fs::read_to_string(log).unwrap().lines().count(), 1);
    checked(
        binary(home)
            .arg("--config")
            .arg(&cfg)
            .env("RUST_LOG", "deskdive::cli=debug")
            .args(["usage", "--log", "error", "--log-file", "override.log"])
            .output()
            .unwrap(),
    );
    assert!(
        fs::read_to_string(home.join(".config/deskdive/run/override.log"))
            .unwrap()
            .contains("DEBUG deskdive::cli")
    );
    deskdive::config::persist::save_runtime_settings(&cfg, &Default::default()).unwrap();
    assert!(
        fs::read_to_string(cfg)
            .unwrap()
            .contains("file='logs/base.log' # retained")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ui_leaves_configured_log_available_for_daemon() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr::null_mut;
    const NAME: &str = "ui_leaves_configured_log_available_for_daemon";
    if std::env::var(CHILD).as_deref() == Ok(NAME) {
        let settings = LoggingSettings {
            file: Some("daemon.log".into()),
            ..Default::default()
        };
        logging::install(&settings, &LogOverrides::default(), ProcessRole::Daemon)
            .unwrap()
            .shutdown();
        return;
    }
    let dir = tempdir().unwrap();
    let home = dir.path();
    let cfg = config(home, "[logging]\nfile='daemon.log'");
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty returns two owned descriptors. Keep the terminal live
    // while the daemon opens its writer after the UI's first output.
    let (master, slave) = unsafe {
        assert_eq!(
            libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()),
            0
        );
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    };
    let mut command = binary(home);
    command
        .arg("--config")
        .arg(cfg)
        .arg("ui")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave);
    let mut ui = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut poll = libc::pollfd {
        fd: master.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll receives a single live descriptor and a writable entry.
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
    let log = home.join(".config/deskdive/run/daemon.log");
    assert!(!log.with_extension("log.lock").exists());
    checked(probe(NAME, home).output().unwrap());
    assert!(log.exists() && ui.try_wait().unwrap().is_none());
    ui.kill().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_stop_reaches_ipc_even_if_the_log_cannot_open() {
    use deskdive::{
        daemon::{DaemonServer, spawn_ipc_server},
        overlay::FakeOverlay,
        telemetry::JsonlLedger,
    };

    for explicit in [false, true] {
        let dir = tempdir().unwrap();
        let home = dir.path();
        fs::write(home.join("blocked"), b"not a directory").unwrap();
        let cfg = config(home, "[logging]\nfile='blocked/daemon.log'");
        let server = DaemonServer::new(
            Arc::new(support::Harness::default()).start().await,
            Arc::new(FakeOverlay::new()),
            cfg.clone(),
            &AppConfig::from_file(&cfg).unwrap(),
            JsonlLedger::new(home.join("ledger")).unwrap(),
        )
        .unwrap();
        let task = spawn_ipc_server(
            home.join(".config/deskdive/run/deskdive.sock"),
            server.clone(),
        )
        .unwrap();
        let mut command = binary(home);
        command.arg("--config").arg(cfg).args(["daemon", "stop"]);
        if explicit {
            command
                .arg("--log-file")
                .arg(home.join("blocked/override.log"));
        }
        let out = checked(
            tokio::process::Command::from(command)
                .output()
                .await
                .unwrap(),
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stderr).contains("stderr"),
            explicit
        );
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(server.cancellation_token().is_cancelled());
    }
}

#[test]
fn invalid_spec_is_sanitized() {
    let home = tempdir().unwrap();
    for args in [
        ["--log", "PRIVATE_CANARY=trace"],
        ["--log-format", PRIVATE],
        ["--log", "app=PRIVATE_CANARY"],
    ] {
        let out = binary(home.path())
            .args(args)
            .arg("usage")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty() && !String::from_utf8_lossy(&out.stderr).contains(PRIVATE));
    }
    let out = checked(
        binary(home.path())
            .env("RUST_LOG", "app=PRIVATE_CANARY")
            .args(["--log", "debug", "usage"])
            .output()
            .unwrap(),
    );
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(stderr.matches("Invalid RUST_LOG").count(), 1);
    assert!(stderr.contains("logging_started") && !stderr.contains(PRIVATE));
    for field in [
        "level='PRIVATE_CANARY'",
        "max_file_bytes=4095",
        "file=''",
        "unknown=true",
    ] {
        let error = AppConfig::from_toml_str(&format!("[logging]\n{field}")).unwrap_err();
        assert!(!error.to_string().contains(PRIVATE));
    }
}

fn safe(value: &dyn std::fmt::Debug) {
    for text in [format!("{value:?}"), format!("{value:#?}")] {
        assert!(
            !text.contains(PRIVATE) && !text.contains("987654") && !text.contains("31415"),
            "{text}"
        );
        assert!(text.len() < 512, "{text}");
    }
}

fn uplink() -> UplinkConfig {
    UplinkConfig {
        kind: UplinkKind::Acp,
        enabled: true,
        executable: format!("missing-{PRIVATE}"),
        argv: vec![PRIVATE.into()],
    }
}

fn media() -> (
    deskdive::surface::frame::LocalFrame,
    deskdive::audio::AudioTapFrame,
) {
    use deskdive::{
        audio::AudioTap,
        surface::{SurfaceBindingRef, frame::*},
    };
    let frame = LocalFrame {
        metadata: FrameMetadata {
            binding: SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 1,
            },
            frame: FrameSequence {
                stream_generation: 1,
                sequence: 1,
            },
            bounds: desktop::Rect {
                x: 987654,
                y: 0,
                width: 1,
                height: 1,
            },
            width: 1,
            height: 1,
            layout_revision: 1,
            source_revision: 1,
            repeat_base: None,
        },
        format: FrameFormat::Rgb3,
        payload: Arc::from(PRIVATE.as_bytes()),
    };
    let tap = AudioTap::new();
    let rx = tap.subscribe(2);
    tap.try_push_mic(987654, &[31415; 320]);
    (frame, rx.try_recv().unwrap())
}

#[test]
fn debug_sensitive_types() {
    use deskdive::{
        config::*, control::*, desktop::semantic::SemanticNode, desktop::*, subprocess::*,
    };
    let (frame, audio) = media();
    let bounds = frame.metadata.bounds;
    let window = WindowInfo {
        id: PRIVATE.into(),
        title: PRIVATE.into(),
        app: Some(PRIVATE.into()),
        editable: None,
        bounds: Some(bounds),
    };
    let observation = Observation {
        observation_id: 987654,
        captured_at: tokio::time::Instant::now(),
        bounds,
        frame: Arc::new(image::RgbaImage::new(20, 20)),
        monitors: vec![],
        active_window: Some(window.clone()),
        pointer: None,
    };
    let input = InputEvent {
        at: tokio::time::Instant::now(),
        server_time_ms: None,
        source: InputSource::Physical,
        kind: InputKind::Key {
            key: PRIVATE.into(),
            pressed: true,
        },
    };
    let node = SemanticNode {
        id: 1,
        parent: None,
        role: PRIVATE.into(),
        protected: false,
        name: Some(PRIVATE.into()),
        bounds: Some(bounds),
    };
    let snapshot = SemanticSnapshot {
        binding: frame.metadata.binding,
        sampled_mono_us: 1,
        topology_revision: 1,
        window: WindowIdentity::from(&window),
        nodes: vec![node.clone()],
        truncated: false,
    };
    let action = Action::Text(PRIVATE.into());
    let update = Update::Ready(action.clone());
    let resolved = ResolvedAction {
        observation_id: 987654,
        bounds,
        step: ResolvedStep::OpenUrl(PRIVATE.into()),
    };
    let held = HeldInputs {
        keys: vec![PRIVATE.into()],
        unresolved: vec![HeldInput::Key(PRIVATE.into())],
        ..Default::default()
    };
    let provider = ProviderConfig {
        kind: PRIVATE.into(),
        endpoint: Some(PRIVATE.into()),
        credential_name: Some(PRIVATE.into()),
        ..Default::default()
    };
    let mut app = AppConfig::default();
    app.providers.insert(PRIVATE.into(), provider.clone());
    let helper = HelperConfig {
        kind: HelperKind::ExternalSurface,
        program: PRIVATE.into(),
        args: vec![PRIVATE.into()],
        timeout: Duration::from_secs(1),
        max_input_bytes: 64,
        max_output_bytes: 64,
    };
    let external = ExternalSurfaceSettings {
        program: PRIVATE.into(),
        args: vec![PRIVATE.into()],
        allow_control: false,
        allow_text: false,
    };
    let values: &[&dyn std::fmt::Debug] = &[
        &observation,
        &window,
        &input,
        &input.kind,
        &node,
        &snapshot,
        &action,
        &update,
        &resolved.step,
        &resolved,
        &HeldKeys::One([PRIVATE.into()]),
        &held.unresolved[0],
        &held,
        &app,
        &provider,
        &uplink(),
        &helper,
        &ExternalPolicy {
            program: PRIVATE.into(),
            args: vec![PRIVATE.into()],
        },
        &external,
        &BrainInput::Text(PRIVATE.into()),
        &BrainEvent::TextDelta(PRIVATE.into()),
        &SpeechEvent::Partial(PRIVATE.into()),
        &Target::Query(PRIVATE.into()),
        &IpcRequest::PromptWithReport {
            text: PRIVATE.into(),
            nonce: uuid::Uuid::new_v4(),
        },
        &IpcResponse::Error {
            code: PRIVATE.into(),
            message: PRIVATE.into(),
        },
        &frame,
        &audio,
    ];
    assert_eq!(values.len(), 27);
    for value in values {
        safe(*value);
    }
    safe(&InputKind::Motion {
        dx: 987654.,
        dy: 987654.,
    });
    assert!(serde_json::to_string(&update).unwrap().contains(PRIVATE));
    assert_eq!(
        serde_json::from_str::<Update>(&serde_json::to_string(&update).unwrap()).unwrap(),
        update
    );
}

#[test]
fn credential_canaries() {
    let Some(log) = capture("credential_canaries", "debug", None, || {
        for prefix in [
            "sk-",
            "ghp_",
            "github_pat_",
            "AIza",
            "AKIA",
            "eyJ",
            "xoxb-",
            "Bearer ",
            "refresh_token=",
            "sig=",
        ] {
            let value = format!("{prefix}{PRIVATE}");
            tracing::warn!(target:"deskdive::cli",value,"credential");
        }
    }) else {
        return;
    };
    assert_eq!(records(&log).len(), 10);
    assert!(!log.contains(PRIVATE) && log.contains("[redacted]"));
}

#[test]
fn header_and_url_canaries() {
    let Some(log) = capture("header_and_url_canaries", "trace", None, || {
        tracing::warn!(target:"deskdive::models",authorization=PRIVATE,cookie=PRIVATE,
            endpoint="https://user:PRIVATE_CANARY@localhost/v1?api_key=PRIVATE_CANARY#PRIVATE_CANARY",
            header="X-API-Key: PRIVATE_CANARY\r\nProxy-Authorization: Basic PRIVATE_CANARY","request");
    }) else {
        return;
    };
    assert!(
        log.contains("https://localhost/v1") && !log.contains(PRIVATE) && !log.contains("user:")
    );
}

#[test]
fn path_canaries() {
    if std::env::var_os(CHILD).is_some() {
        let guard = install("warn", LogFormat::Text, None, 0);
        let home = std::env::home_dir().unwrap();
        let path = home.join("safe");
        tracing::warn!(target:"deskdive::cli",path=%path.display(),
            unix=?BrainInput::Text("/home/PRIVATE_CANARY/config".into()),
            windows=?BrainInput::Text(r"C:\Users\PRIVATE_CANARY\config".into()),"paths");
        guard.shutdown();
        return;
    }
    let dir = tempdir().unwrap();
    let homes = [
        dir.path().to_owned(),
        #[cfg(unix)]
        PathBuf::from(r"C:\Users\PRIVATE_CANARY"),
    ];
    for home in homes {
        let log =
            String::from_utf8(checked(probe("path_canaries", &home).output().unwrap()).stderr)
                .unwrap();
        assert!(
            !log.contains(PRIVATE)
                && !log.contains(home.to_str().unwrap())
                && log.contains('~')
                && log.contains("safe"),
            "{log}"
        );
    }
}

#[test]
fn acp_launch_canaries() {
    let Some(log) = capture("acp_launch_canaries", "warn", None, || {
        let agent = deskdive::daemon::uplink::from_config(&uplink()).unwrap();
        let error = current()
            .block_on(agent.prompt(PRIVATE.into()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }) else {
        return;
    };
    assert!(!log.contains(PRIVATE));
    let lines = records(&log);
    assert_eq!(lines.len(), 1);
    let fields = &lines[0]["fields"];
    assert_eq!(fields["message"], "acp_launch_failed");
    assert_eq!(fields["stage"], "spawn");
    assert_eq!(fields["kind"], "NotFound");
    assert!(fields["os_error"].is_number());
}

#[test]
fn media_canaries() {
    let Some(log) = capture("media_canaries", "trace", None, || {
        let (frame, audio) = media();
        tracing::debug!(target:"deskdive::audio",?frame,?audio,video=?BrainInput::Audio(vec![31415;12]),
            speech=?SpeechEvent::Audio(vec![31415;12]),"media");
    }) else {
        return;
    };
    assert!(!log.contains("31415") && !log.contains("987654") && !log.contains(PRIVATE));
    assert!(log.contains("LocalFrame") && log.contains("AudioTapFrame"));
}

#[test]
fn line_integrity() {
    if std::env::var_os(CHILD).is_some() {
        let format = std::env::var("FORMAT").unwrap().parse().unwrap();
        let guard = install("trace", format, None, 0);
        tracing::info!(target:"deskdive::logging",value="abc\r\nFAKE\0\x1b[31m\x1b]0;evil\x07\u{0085}\u{2028}\u{2029}","one");
        tracing::info!(target:"deskdive::logging",value="💡".repeat(512),"two");
        guard.shutdown();
        return;
    }
    let home = tempdir().unwrap();
    for format in ["text", "jsonl"] {
        let output = checked(
            probe("line_integrity", home.path())
                .env("FORMAT", format)
                .output()
                .unwrap(),
        );
        let log = String::from_utf8(output.stderr).unwrap();
        assert!(log.ends_with('\n') && log.contains("one") && log.contains("two"));
        for line in log.lines() {
            assert!(line.len() < 4096 && !line.starts_with("FAKE"));
            assert!(
                !line
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            );
            if format == "jsonl" {
                assert!(serde_json::from_str::<Value>(line).is_ok());
            }
        }
    }
}

#[test]
fn legitimate_diagnostics_survive() {
    let Some(log) = capture("legitimate_diagnostics_survive", "info", None, || {
        tracing::info!(target:"deskdive::control",keyboard=true,token_count=5415,authorization_required=false,
            os_error=5,http_status=400,rpc_code=-32602,elapsed_us=123456_u128,session_tag="a73fb77d", "admission");
    }) else {
        return;
    };
    let f = &records(&log)[0]["fields"];
    assert_eq!(f["token_count"], 5415);
    assert_eq!(f["http_status"], 400);
    assert_eq!(f["rpc_code"], -32602);
    assert_eq!(f["os_error"], 5);
    assert_eq!(f["elapsed_us"], 123456);
    assert_eq!(f["session_tag"], "a73fb77d");
    assert_eq!(f["keyboard"], true);
    assert_eq!(f["authorization_required"], false);
}

async fn provider(dev: bool, success: bool) -> (Output, String) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let home = tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let file = config(
        home.path(),
        &format!(
            r#"
[routing]
brain="chat"
speech="disabled"
[providers.chat]
kind="openai-compat"
model="example"
endpoint="http://{}/PRIVATE_CANARY/v1"
"#,
            listener.local_addr().unwrap()
        ),
    );
    let log = home.path().join("logs.jsonl");
    let mut cmd = binary(home.path());
    cmd.args(["--log", "trace", "--log-format", "jsonl", "--log-file"])
        .arg(&log)
        .arg("--config")
        .arg(file)
        .args(["run", "--headless", "--text-only", "--prompt", PRIVATE]);
    if dev {
        cmd.arg("--dev");
    }
    let work = async {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let mut size = None;
        loop {
            let mut field = String::new();
            assert!(stream.read_line(&mut field).await.unwrap() > 0);
            if field == "\r\n" {
                break;
            }
            if let Some(n) = field.to_lowercase().strip_prefix("content-length: ") {
                size = Some(n.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; size.unwrap()];
        stream.read_exact(&mut body).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains(PRIVATE));
        let response = if success {
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"result\"},\"finish_reason\":\"stop\"}]}\n\n"
        } else {
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":{\"code\":\"PRIVATE_CANARY\",\"message\":\"PRIVATE_CANARY\"}}"
        };
        stream.write_all(response.as_bytes()).await.unwrap();
    };
    let mut process = tokio::process::Command::from(cmd);
    let output = process.kill_on_drop(true).output();
    let (out, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(output, work)
    })
    .await
    .unwrap();
    (out.unwrap(), fs::read_to_string(log).unwrap())
}

#[tokio::test]
async fn provider_error_canaries() {
    let (out, log) = provider(false, false).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        !log.contains(PRIVATE) && !log.contains("127.0.0.1"),
        "{log}"
    );
    let lines = records(&log);
    let failed = lines
        .iter()
        .find(|r| r["fields"]["message"] == "command_failed")
        .expect("terminal failure");
    assert_eq!(failed["fields"]["http_status"], 400);
    assert_eq!(failed["target"], "deskdive::control");
    assert!(failed["fields"]["session_tag"].is_string());
}

fn mcp(home: &Path, level: &str, format: &str) -> Output {
    let mut child = binary(home)
        .args(["mcp", "--headless", "--log", level, "--log-format", format])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
"#,
        )
        .unwrap();
    checked(child.wait_with_output().unwrap())
}

#[test]
fn mcp_stdout_is_identical() {
    let dir = tempdir().unwrap();
    let baseline = mcp(dir.path(), "warn", "text");
    let expected = records(std::str::from_utf8(&baseline.stdout).unwrap());
    assert_eq!(expected.len(), 2);
    assert!(expected[1]["result"]["tools"].is_array());
    for format in ["text", "jsonl"] {
        for level in ["warn", "debug", "trace"] {
            let out = mcp(dir.path(), level, format);
            assert_eq!(out.stdout, baseline.stdout);
            assert!(!String::from_utf8_lossy(&out.stderr).contains("[dev]"));
        }
    }
}

fn json(out: &Output) -> Value {
    assert_eq!(
        out.stdout.iter().filter(|&&b| b == b'\n').count(),
        1,
        "{out:?}"
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn management_json_is_single_result() {
    let home = tempdir().unwrap();
    for action in [&["usage"][..], &["history"], &["daemon", "logs"]] {
        let out = checked(
            binary(home.path())
                .args(["--json", "--log", "debug", "--log-format", "jsonl"])
                .args(action)
                .output()
                .unwrap(),
        );
        let result = json(&out);
        if action == ["daemon", "logs"] {
            assert_eq!(result, serde_json::json!({"logs":[]}));
        }
        assert!(String::from_utf8_lossy(&out.stderr).contains("logging_started"));
    }
    let bad = config(home.path(), "[logging]\nlevel='PRIVATE_CANARY'");
    let out = binary(home.path())
        .args(["daemon", "start", "--json", "--config"])
        .arg(bad)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(json(&out)["detail"]["stage"], "config");
    assert!(!String::from_utf8_lossy(&out.stdout).contains(PRIVATE));
    let out = binary(home.path())
        .args(["daemon", "start", "--json", "--log-file"])
        .arg(home.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(json(&out)["detail"]["stage"], "logging");
}

#[test]
fn events_are_independent() {
    let Some(log) = capture("events_are_independent", "control=debug", None, || {
        current().block_on(async {
            let io = Arc::new(support::Harness::default());
            let mut cfg = support::config();
            cfg.session_events.enabled = true;
            let control = io.start_with_config(cfg).await;
            let reader = control.session_events().await.unwrap();
            use deskdive::session_events::SessionEventStream;
            let before = reader.read_after(0);
            tracing::debug!(target:"deskdive::control","only_operational");
            assert_eq!(before, reader.read_after(0));
            control.pause().await.unwrap();
            let events = reader.read_after(0);
            assert!(events.len() > before.len());
            assert!(
                !serde_json::to_string(&events)
                    .unwrap()
                    .contains("only_operational")
            );
            control.stop().await.unwrap();
        });
    }) else {
        return;
    };
    assert!(log.contains("only_operational"));
    assert!(!log.contains("session_id") && !log.contains("authority_revoked"));
}

#[tokio::test]
async fn dev_remains_explicit() {
    for dev in [false, true] {
        let (out, log) = provider(dev, true).await;
        let out = checked(out);
        assert_eq!(String::from_utf8_lossy(&out.stderr).contains("[dev]"), dev);
        assert!(!log.contains("[dev]") && !log.contains(PRIVATE));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "result");
    }
}

#[test]
fn print_config_ignores_logging() {
    let home = tempdir().unwrap();
    let file = home.path().join("unwanted.log");
    let mut cmd = binary(home.path());
    cmd.args([
        "mcp",
        "--print-config",
        "--headless",
        "--locale",
        "de",
        "--hud",
        "auto",
    ]);
    let before = checked(cmd.output().unwrap());
    let after = checked(
        cmd.args([
            "--log",
            "PRIVATE_CANARY=trace",
            "--log-format",
            "jsonl",
            "--log-file",
        ])
        .arg(&file)
        .env("RUST_LOG", "bad spec!")
        .output()
        .unwrap(),
    );
    assert_eq!(before.stdout, after.stdout);
    assert!(
        after.stderr.is_empty()
            && !file.exists()
            && fs::read_dir(home.path()).unwrap().next().is_none()
    );
}

fn rotate(name: &str, root: &Path) -> bool {
    if std::env::var_os(CHILD).is_some() {
        let path = PathBuf::from(std::env::var_os("LOG_PATH").unwrap());
        let lock = path.with_extension("lock");
        let guard = install("info", LogFormat::Jsonl, Some(path), 4096);
        for index in 0..115 {
            tracing::info!(target:"deskdive::daemon",index,padding="ABCDEFGHIJKLMNOPQRSTUVWXYZ","rotation");
        }
        guard.shutdown();
        // Wait for the detached writer thread to finish rotating before the child exits.
        fs::File::open(lock).unwrap().lock().unwrap();
        return false;
    }
    checked(
        probe(name, root)
            .env("LOG_PATH", root.join("active"))
            .output()
            .unwrap(),
    );
    true
}

#[test]
fn rotation_is_bounded() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    if !rotate("rotation_is_bounded", root) {
        return;
    }
    for name in ["active", "active.1"] {
        let path = root.join(name);
        let size = path.metadata().unwrap().len();
        assert!((1..=4096).contains(&size));
        assert!(!records(&fs::read_to_string(&path).unwrap()).is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
    assert!(!root.join("active.2").exists());
    assert_eq!(fs::read_dir(root).unwrap().count(), 3);
}

#[test]
fn tail_crosses_rotation() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    if !rotate("tail_crosses_rotation", home) {
        return;
    }
    let path = home.join("active");
    let active = fs::read_to_string(&path).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"partial")
        .unwrap();
    let lock = fs::File::open(home.join("active.lock")).unwrap();
    lock.try_lock().unwrap();
    let out = checked(
        binary(home)
            .args(["daemon", "logs", "--json", "--log-file"])
            .arg(&path)
            .output()
            .unwrap(),
    );
    let lines: Vec<String> = serde_json::from_value(json(&out)["logs"].clone()).unwrap();
    assert!(lines.len() > active.lines().count() && lines.len() <= 200);
    let indices: Vec<u64> = lines
        .iter()
        .map(|s| {
            serde_json::from_str::<Value>(s).unwrap()["fields"]["index"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(indices.last(), Some(&114));
    assert!(indices.windows(2).all(|w| w[1] == w[0] + 1));
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    for i in 0..250 {
        writeln!(writer, "{i}").unwrap();
    }
    drop(writer);
    let out = checked(
        binary(home)
            .args(["--log-file"])
            .arg(&path)
            .args(["daemon", "logs", "--json"])
            .output()
            .unwrap(),
    );
    let result = json(&out);
    assert_eq!(result["logs"].as_array().unwrap().len(), 200);
    assert_eq!(result["logs"][0], "50");
}

#[test]
fn diskless_creates_no_logs() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let cfg = config(
        home,
        "[logging]\nlevel='trace'\nfile='daemon.log'\nmax_file_bytes=0",
    );
    let log = home.join("none.log");
    checked(
        binary(home)
            .arg("--config")
            .arg(cfg)
            .arg("--log-file")
            .arg(&log)
            .arg("usage")
            .output()
            .unwrap(),
    );
    let out = checked(
        binary(home)
            .args(["daemon", "logs", "--log-file"])
            .arg(&log)
            .arg("--json")
            .output()
            .unwrap(),
    );
    assert_eq!(json(&out)["logs"], serde_json::json!([]));
    for path in [&log, &home.join(".config/deskdive/run/daemon.log")] {
        assert!(!path.exists() && !path.with_extension("log.lock").exists());
    }
}

#[test]
fn full_queue_drops() {
    let Some(log) = capture("full_queue_drops", "trace", None, || {
        // Hold the worker's actual sink while filling the bounded queue.
        let _stall = io::stderr().lock();
        for i in 0..1024 {
            tracing::trace!(target:"deskdive::logging",i,"queued");
        }
    }) else {
        return;
    };
    let lines = records(&log);
    let dropped = lines.iter().find(|r| r["name"] == "log_dropped").unwrap()["fields"]["count"]
        .as_u64()
        .unwrap();
    assert!(dropped >= 767);
    assert_eq!(lines.len() as u64 - 1 + dropped, 1024);
}

#[test]
fn shutdown_is_bounded() {
    if std::env::var_os(CHILD).is_some() {
        let guard = install("info", LogFormat::Text, None, 0);
        let stall = io::stderr().lock();
        tracing::info!(target:"deskdive::cli","stalled");
        let started = Instant::now();
        guard.shutdown();
        let elapsed = started.elapsed();
        drop(stall);
        assert!(elapsed <= Duration::from_millis(250), "{elapsed:?}");
        return;
    }
    let home = tempdir().unwrap();
    let normal = checked(
        binary(home.path())
            .args(["--log", "debug", "usage"])
            .output()
            .unwrap(),
    );
    assert!(String::from_utf8_lossy(&normal.stderr).contains("logging_started"));
    checked(probe("shutdown_is_bounded", home.path()).output().unwrap());
    #[cfg(target_os = "linux")]
    {
        use std::io::{BufRead, BufReader};
        let log = home.path().join("interrupt.log");
        let mut child = binary(home.path())
            .args(["mcp", "--headless", "--log", "debug", "--log-file"])
            .arg(&log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(line.contains("tools"));
        assert!(
            Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(child.wait().unwrap().code(), Some(130));
        assert!(fs::read_to_string(log).unwrap().contains("MCP ready"));
    }
}

#[test]
fn takeover_is_independent() {
    if std::env::var_os(CHILD).is_none() {
        for level in [LoggingSettings::default().level.as_str(), "control=debug"] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("takeover.log");
            checked(
                probe("takeover_is_independent", dir.path())
                    .env("LOG_PATH", &path)
                    .env("LEVEL", level)
                    .output()
                    .unwrap(),
            );
            let log = fs::read_to_string(path).unwrap();
            assert!(!log.contains(PRIVATE) && !log.contains("987654"), "{log}");
            if level == "warn" {
                assert!(log.is_empty(), "{log}");
            } else {
                let lines = records(&log);
                let event = lines
                    .iter()
                    .find(|r| r["name"] == "takeover_settled")
                    .unwrap();
                let f = &event["fields"];
                assert_eq!(f["input_class"], "keyboard");
                assert_eq!(f["review_state"], "none");
                assert_eq!(f["release_state"], "known");
                assert_eq!(f["held_after"], 0);
                assert_eq!(f["active_control"], true);
                assert!(f["release_elapsed_us"].is_number() && f["session_tag"].is_string());
                let motion = lines
                    .iter()
                    .find(|r| {
                        r["name"] == "takeover_settled" && r["fields"]["input_class"] == "motion"
                    })
                    .expect("motion takeover after release");
                assert_eq!(motion["fields"]["threshold_exceeded"], true);
                let mut rejected = lines
                    .iter()
                    .filter(|r| r["fields"]["message"] == "observation_rejected");
                let rejection = rejected.next().expect("debug rejection");
                assert_eq!(rejection["target"], "deskdive::control");
                assert_eq!(rejection["fields"]["stage"], "owner_reject");
                assert_eq!(rejection["fields"]["kind"], "stale_observation");
                assert_eq!(rejection["fields"]["from_brain"], false);
                assert!(rejected.next().is_none(), "protected input logged");
                assert!(!log.contains("release_reconciled") && !log.contains("omitted_fields"));
            }
        }
        return;
    }
    let path = PathBuf::from(std::env::var_os("LOG_PATH").unwrap());
    let guard = install(
        &std::env::var("LEVEL").unwrap(),
        LogFormat::Jsonl,
        Some(path.clone()),
        65536,
    );
    current().block_on(async {
        let io = Arc::new(support::Harness {
            entry: Some(desktop::TextEntryEvidence::Protected),
            ..Default::default()
        });
        let owner = io.start().await;
        let mut env = support::envelope(&owner.status().await.unwrap());
        env.observation_id = Some(987654);
        env.command_id = PRIVATE.into();
        for update in [
            Update::SemanticAction {
                intent: PRIVATE.into(),
                target: PRIVATE.into(),
                expected_effect: PRIVATE.into(),
            },
            Update::Ready(Action::Text(PRIVATE.into())),
            Update::SemanticAction {
                intent: "clipboard_paste".into(),
                target: PRIVATE.into(),
                expected_effect: PRIVATE.into(),
            },
        ] {
            assert!(matches!(
                owner.submit(env.clone(), update).await.unwrap(),
                control::ResultMsg::Nack { reason, .. } if reason == "Stale observation"
            ));
        }
        owner.command(PRIVATE.into()).await.unwrap();
        let token = io.brains.lock().unwrap()[0].0.cancellation_token.clone();
        io.trace.lock().unwrap().clear();
        let input_lock = io.actuator.lock().await;
        io.physical(InputKind::Key {
            key: PRIVATE.into(),
            pressed: true,
        });
        tokio::time::timeout(Duration::from_secs(2), token.cancelled())
            .await
            .unwrap();
        assert!(
            !fs::read_to_string(&path)
                .unwrap()
                .contains("takeover_settled")
        );
        assert!(!io.trace.lock().unwrap().contains(&"release"));
        drop(input_lock);
        let status = owner.status().await.unwrap();
        assert!(io.trace.lock().unwrap().contains(&"release"));
        assert_eq!(
            status.pause_cause,
            Some(control::PauseCause::PhysicalTakeover)
        );
        assert!(!status.error_pause);
        owner.resume().await.unwrap();
        owner.command(PRIVATE.into()).await.unwrap();
        for _ in 0..2 {
            io.physical(InputKind::Motion {
                dx: 3.987654,
                dy: 0.,
            });
        }
        assert_eq!(
            owner.status().await.unwrap().pause_cause,
            Some(control::PauseCause::PhysicalTakeover)
        );
        owner.resume().await.unwrap();
        let current = support::envelope(&owner.status().await.unwrap());
        let protected = owner
            .submit(current, Update::Ready(Action::Text(PRIVATE.into())))
            .await
            .unwrap();
        assert!(matches!(protected, control::ResultMsg::Failed(reason) if reason == "protected_entry"));
        // Even an otherwise loggable refusal stays silent while entry is protected.
        let mut stale = support::envelope(&owner.status().await.unwrap());
        stale.observation_id = Some(987654);
        let rejected = owner
            .submit(stale, Update::Ready(Action::Wait(Duration::ZERO)))
            .await
            .unwrap();
        assert!(matches!(rejected, control::ResultMsg::Nack { reason, .. } if reason == "Stale observation"));
        owner.stop().await.unwrap();
    });
    guard.shutdown();
}
