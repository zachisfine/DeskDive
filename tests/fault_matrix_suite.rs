//! Offline process and wire regressions. Run with --nocapture for the JPEG table.
//! F01..F12 cross the prompt boundary (closed stdin, Linux PTY and resident).
//! MCP has no Brain route. Exercise its own startup, capture and framing errors.
#[path = "fixtures/fault/mod.rs"]
mod fault;
#[path = "control_support.rs"]
pub mod support;

#[cfg(target_os = "linux")]
use fault::process::linux::{Display, Resident};

use fault::{
    http::{self, Fault},
    process::{self, Home},
};
use serde_json::{Value, json};
use std::fs;

#[tokio::test]
async fn f01_f07_http_status_is_visible_and_redacted() {
    for code in http::STATUSES {
        standalone(Fault::Status(code)).await;
    }
}

// C2-X intentionally permits provider labels like "invalid_request". A
// private value can have the same shape. Keep the stricter release check
// reproducible with --ignored, separate from the body/header canaries.
#[tokio::test]
#[ignore = "GATED F01-F07: C2-X prints label-shaped error.code values on standalone stderr"]
async fn gated_provider_labels_never_echo_body_canaries() {
    let mut leaked = vec![];
    for code in http::STATUSES {
        let home = Home::new();
        let peer = fault::listen().await;
        home.configure(&http::config(&peer));
        let mut cmd = home.logged(process::RUN);
        let label = format!("C3_PRIVATE_code_{code}");
        let (output, ()) = tokio::join!(
            fault::bounded(cmd.output()),
            http::reject(&peer, code, &label)
        );
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(text.contains(&format!("HTTP {code}")));
        if text.contains("C3_PRIVATE") {
            leaked.push(code);
        }
        home.failure_records(1, "Brain", "Transport", Some(code));
        no_requests(peer);
    }
    assert!(
        leaked.is_empty(),
        "stderr echoed error.code for HTTP {leaked:?}"
    );
}

#[tokio::test]
async fn f08_f12_malformed_streams_tools_and_timeouts() {
    for fault in http::STREAMS {
        standalone(fault).await;
    }
}

async fn standalone(fault: Fault) {
    let home = Home::new();
    let peer = fault::listen().await;
    home.configure(&http::config(&peer));
    let (out, ()) = tokio::join!(home.prompt(), fault.serve(&peer));
    no_requests(peer);
    if matches!(fault, Fault::Mixed) {
        out.exit(0);
        assert_eq!(out.stdout.trim(), "corrected");
        assert!(!out.stderr.contains("Paused"));
        assert!(!home.logs().is_empty());
    } else {
        out.failure(&fault.reason());
        home.failure_records(1, "Brain", fault.kind(), fault.status());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn attached_failures_preserve_resident_and_report_exactly_once() {
    let display = Display::start().await;
    let peer = fault::listen().await;
    let home = Home::new();
    home.configure(&http::config(&peer));
    let mut daemon = Resident::start(&home, &display).await;
    let mut expected = Vec::new();
    for fault in http::matrix() {
        let client = process::run(home.command(process::RUN));
        // Attached clients receive typed failures, including when a provider
        // chooses an otherwise printable error label.
        let response = async {
            if let Some(code) = fault.status() {
                http::reject(&peer, code, &format!("C3_PRIVATE_code_{code}")).await;
            } else {
                fault.serve(&peer).await;
            }
        };
        let (out, ()) = tokio::join!(client, response);
        if matches!(fault, Fault::Mixed) {
            out.exit(0);
            daemon.check(false).await;
        } else {
            daemon.failure(&out, fault.kind()).await;
            if let Some(code) = fault.status() {
                assert!(out.stderr.contains(&format!("HTTP {code}")));
            }
            expected.push((json!(fault.kind()), json!(fault.status())));
        }
    }
    daemon.stop().await;
    no_requests(peer);
    let mut failures: Vec<_> = home
        .logs()
        .into_iter()
        .filter(|r| r["fields"]["message"] == "command_failed")
        .collect();
    failures.sort_by_key(|r| r["fields"]["turn"].as_u64().unwrap());
    for record in &failures {
        assert_eq!(record["fields"]["stage"], "Brain");
        assert!(record["fields"]["pause"].is_number());
    }
    assert_eq!(
        failures
            .iter()
            .map(|r| (
                r["fields"]["kind"].clone(),
                r["fields"]["http_status"].clone()
            ))
            .collect::<Vec<_>>(),
        expected
    );
    home.assert_rotation();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn f20_acp_spawn_warning_once_for_a_missing_executable_with_spaces() {
    let display = Display::start().await;
    let home = Home::new();
    home.configure(
        r#"version=1
[routing]
brain="disabled"
speech="disabled"
[uplinks.missing]
kind="acp"
enabled=true
executable="./C3_PRIVATE_missing agent/launcher"
argv=["C3_PRIVATE_arg"]
"#,
    );
    let mut daemon = Resident::start(&home, &display).await;
    let out =
        process::run(home.command(&["uplink", "prompt", "missing", "C3_PRIVATE_job", "--json"]))
            .await;
    out.exit(1);
    assert!(out.stderr.contains("error:"));
    assert_eq!(
        serde_json::from_str::<Value>(&out.stdout).unwrap()["ok"],
        false
    );
    daemon.check(false).await;
    daemon.stop().await;
    let records = home.logs();
    let warnings: Vec<_> = records
        .iter()
        .filter(|r| r["fields"]["message"] == "acp_launch_failed")
        .collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["level"], "WARN");
    let fields = &warnings[0]["fields"];
    assert_eq!(fields["stage"], "spawn");
    assert_eq!(fields["kind"], "NotFound");
    assert_eq!(fields["os_error"], libc::ENOENT);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn f16_ollama_258_recovery_requires_delivery() {
    use std::os::unix::fs::PermissionsExt;
    const NAME: &str = "f16_ollama_258_recovery_requires_delivery";
    if std::env::var("C3_SUBTEST").as_deref() != Ok(NAME) {
        // launch_app invokes gtk-launch. Confine PATH to the child's private
        // directory and record the dispatch instead of opening a real app.
        let root = tempfile::tempdir().unwrap();
        let launcher = root.path().join("gtk-launch");
        fs::write(&launcher, "#!/bin/sh\nprintf '%s\\n' \"$@\" >> launches\n").unwrap();
        fs::set_permissions(launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .env_clear()
            .env("C3_SUBTEST", NAME)
            .env("HOME", root.path())
            .env("PATH", root.path())
            .env("XDG_DATA_HOME", root.path())
            .env("XDG_DATA_DIRS", root.path())
            .current_dir(root.path())
            .args(["--exact", NAME, "--nocapture"])
            .kill_on_drop(true);
        let out = process::run(child).await;
        out.exit(0);
        assert!(out.stdout.contains("1 passed"));
        assert_eq!(
            fs::read_to_string(root.path().join("launches")).unwrap(),
            "Notes\nNotes\nNotes\n"
        );
        println!(
            "Ollama #258: inspect + wait recovered, withheld acknowledgement blocked actuation"
        );
        return;
    }
    assert_eq!(
        std::env::var_os("PATH").unwrap(),
        std::env::current_dir().unwrap()
    );
    for (refresh, ack) in [("inspect", true), ("wait", true), ("inspect", false)] {
        fault::bounded(fault::wire::recovery(refresh, ack)).await;
    }
}

fn no_requests(listener: tokio::net::TcpListener) {
    assert_eq!(
        listener.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn f13_f17_invalid_config_fails_before_startup() {
    let listener = fault::listen().await;
    let missing = http::config(&listener).replace("model=\"test-model\"", "");
    for (config, reason) in [
        (missing.as_str(), "missing a required 'model'"),
        ("[bad C3_PRIVATE_toml", "Invalid configuration TOML"),
    ] {
        let home = Home::new();
        home.configure(config);
        for args in [process::RUN, &["mcp", "--headless"][..]] {
            let mut cmd = home.logged(args);
            cmd.arg("--config").arg(home.config.join("deskdive.toml"));
            let out = process::run(cmd).await;
            out.exit(3);
            assert!(
                out.stdout.is_empty() && out.stderr.contains(reason),
                "{}",
                out.stderr
            );
        }
        assert_eq!(
            home.bootstrap_error(3).await,
            json!({"stage":"config","code":"invalid_config"})
        );
        let out = process::run(home.command(&["daemon", "start", "--json"])).await;
        out.exit(3);
        let json: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(json["detail"]["stage"], "config");
        home.logs();
    }
    no_requests(listener);
}

#[tokio::test]
async fn f14_zero_session_budget_blocks_before_upload() {
    let listener = fault::listen().await;
    let home = Home::new();
    home.configure(&format!(
        "{}\n[control]\nmax_session_micro_usd=0",
        http::config(&listener)
    ));
    home.prompt()
        .await
        .failure("Session spending limit reached");
    home.failure_records(1, "Brain", "Unavailable", None);
    #[cfg(target_os = "linux")]
    {
        let display = Display::start().await;
        let mut daemon = Resident::start(&home, &display).await;
        let out = process::run(home.command(process::RUN)).await;
        daemon.failure(&out, "Unavailable").await;
        daemon.stop().await;
        home.failure_records(2, "Brain", "Unavailable", None);
    }
    no_requests(listener);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn f15_missing_monitor_prevents_dispatch() {
    let home = Home::new();
    let listener = fault::listen().await;
    home.configure(&format!(
        "{}\n[control]\nmonitor_id='missing'",
        http::config(&listener)
    ));
    let display = Display::start().await;
    let mut cmd = home.logged(process::RUN);
    display.attach(&mut cmd);
    let out = process::run(cmd).await;
    out.exit(1);
    assert!(out.stderr.contains("Invalid input: monitor missing"));
    assert!(out.stdout.is_empty());
    let mut daemon = Resident::start(&home, &display).await;
    let attached = process::run(home.command(process::RUN)).await;
    attached.failure("Command failed (Desktop, Failed)");
    daemon.check(true).await;
    daemon.resume().await;
    daemon.stop().await;
    no_requests(listener);
    home.failure_records(2, "Desktop", "Failed", None);
}

#[tokio::test]
async fn f15_f17_headless_mcp_error_is_framed_and_stdout_stays_clean() {
    let home = Home::new();
    let mut baseline = None;
    for invalid in [false, true] {
        let out = home.mcp(invalid).await;
        out.exit(0);
        assert_eq!(
            out.stderr.matches("Invalid RUST_LOG").count(),
            usize::from(invalid)
        );
        let replies = out
            .stdout
            .strip_suffix('\n')
            .unwrap()
            .split('\n')
            .enumerate()
            .map(|(i, line)| {
                assert_eq!(line, line.trim());
                let reply: Value = serde_json::from_str(line).unwrap();
                assert_eq!(reply["jsonrpc"], "2.0");
                assert_eq!(reply["id"], i + 1);
                reply
            })
            .collect::<Vec<_>>();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "deskdive");
        #[cfg(target_os = "linux")]
        {
            assert_eq!(replies[1]["error"]["code"], -32000);
            assert!(
                replies[1]["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("unavailable")
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert!(replies[1]["result"].is_null());
            let code = replies[1]["error"]["code"].as_i64();
            let message = replies[1]["error"]["message"].as_str().unwrap();
            assert!(
                (code == Some(-32000) && message.contains("unavailable"))
                    || (code == Some(-32602) && message.contains("missing")),
                "unexpected error reply: {}",
                replies[1]
            );
        }
        assert!(replies[2]["result"]["tools"].is_array());
        if let Some(first) = baseline {
            assert_eq!(out.stdout, first);
        }
        baseline = Some(out.stdout);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn f18_refuse_symlink_log_dir_and_preserve_read_only_host_config() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = Home::new();
    let dir = home.config.join("C3_PRIVATE_target");
    fs::create_dir(&dir).unwrap();
    symlink(&dir, home.config.join("run")).unwrap();
    assert_eq!(
        home.bootstrap_error(1).await,
        json!({"stage":"logging","code":"failed"})
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

    let file = dir.join("host.json");
    let original = r#"{"label":"C3_PRIVATE_host"}"#;
    fs::write(&file, original).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let mut cmd = home.command(&["connect", "antigravity", "--json", "--host-config"]);
    cmd.arg(&file);
    let out = process::run(cmd).await;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    out.exit(3);
    assert_eq!(
        serde_json::from_str::<Value>(&out.stdout).unwrap()["error"],
        "config"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
}

#[tokio::test]
async fn f19_connect_preserves_bom_and_unmanaged_host_entries() {
    let home = Home::new();
    let file = home.config.join("host config.json");
    let original =
        json!({"mcpServers":{"other":{"command":"C3_PRIVATE_app"}},"label":"保留\u{feff}内容"});
    fs::write(&file, format!("\u{feff}{original}")).unwrap();
    for action in ["connect", "connect", "disconnect"] {
        let mut cmd = home.command(&[action, "antigravity", "--json", "--host-config"]);
        cmd.arg(&file);
        let out = process::run(cmd).await;
        out.exit(0);
        let saved = fs::read_to_string(&file).unwrap();
        let mut actual: Value =
            serde_json::from_str(saved.strip_prefix('\u{feff}').unwrap()).unwrap();
        if action == "connect" {
            let registered = actual["mcpServers"]
                .as_object_mut()
                .unwrap()
                .remove("deskdive")
                .unwrap();
            assert_eq!(registered.as_object().unwrap().len(), 2);
            assert_eq!(registered["args"], json!(["mcp"]));
            assert_eq!(
                fs::canonicalize(registered["command"].as_str().unwrap()).unwrap(),
                fs::canonicalize(process::BIN).unwrap()
            );
        }
        assert_eq!(actual, original);
    }
}

#[test]
fn f20_launcher_validation_with_spaces_cmd_and_node_exe() {
    use deskdive::{
        config::{UplinkConfig, UplinkKind},
        daemon::uplink::from_config,
    };
    let config = |exe: &str, arg: &str| UplinkConfig {
        enabled: true,
        kind: UplinkKind::LocalStream,
        executable: exe.into(),
        argv: vec![arg.into()],
    };
    let token_arg = ["--tok", "en=", "C3_PRIVATE_arg"].concat();
    for (exe, arg) in [
        ("", "agent"),
        ("Agent Folder/agent.Cmd", "agent"),
        ("Agent Folder/node.exe", token_arg.as_str()),
    ] {
        assert_eq!(
            from_config(&config(exe, arg)).err().unwrap().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
    assert!(from_config(&config("Agent Folder/agent", "single argument")).is_ok());
}

#[test]
#[ignore = "GATED F20: C2-X accepts a direct node.exe command with ordinary arguments"]
fn gated_node_exe_is_refused_independently_of_its_arguments() {
    use deskdive::{
        config::{UplinkConfig, UplinkKind},
        daemon::uplink::from_config,
    };
    let command = UplinkConfig {
        enabled: true,
        kind: UplinkKind::LocalStream,
        executable: "node.exe".into(),
        argv: vec!["agent.js".into()],
    };
    assert!(
        matches!(from_config(&command),Err(e) if e.kind()==std::io::ErrorKind::InvalidInput),
        "launcher validation admitted node.exe"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pty_run_reports_before_eof() {
    for fault in http::matrix() {
        let home = Home::new();
        let peer = fault::listen().await;
        home.configure(&http::config(&peer));
        let reason = fault.reason();
        let console = process::terminal(home.logged(process::RUN), Some((&reason, b"\x04")));
        let (out, ()) = tokio::join!(console, fault.serve(&peer));
        no_requests(peer);
        if matches!(fault, Fault::Mixed) {
            out.exit(0);
            assert!(out.stderr.contains("corrected") && !out.stderr.contains("Paused"));
            assert!(!home.logs().is_empty());
        } else {
            out.failure(&reason);
            home.failure_records(1, "Brain", fault.kind(), fault.status());
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pty_ui_restores_terminal_and_reports_invalid_config() {
    let home = Home::new();
    let peer = fault::listen().await;
    home.configure(&http::config(&peer));
    let ui = process::terminal(home.command(&["ui"]), Some(("\x1b[?1049h", b"q"))).await;
    ui.exit(0);
    assert!(
        ui.stderr.contains("DeskDive") && ui.stderr.contains("\x1b[?1049l"),
        "{}",
        ui.stderr
    );
    home.configure("[bad C3_PRIVATE_toml");
    let failed = process::terminal(home.command(&["ui"]), None).await;
    failed.exit(3);
    assert!(
        failed.stderr.contains("Invalid configuration TOML"),
        "{}",
        failed.stderr
    );
}

#[tokio::test]
async fn f12_realtime_timeout_and_midstream_drop() {
    for drop_stream in [false, true] {
        let listener = fault::listen().await;
        let home = Home::new();
        home.configure(&fault::realtime::config(
            &listener,
            768,
            if drop_stream { 5 } else { 2 },
        ));
        let peer = fault::realtime::failure(&listener, drop_stream);
        let (out, ()) = fault::bounded(async { tokio::join!(home.prompt(), peer) }).await;
        let reason = if drop_stream { "WebSocket" } else { "deadline" };
        out.failure(reason);
        let kind = if drop_stream { "Transport" } else { "Deadline" };
        home.failure_records(1, "Brain", kind, None);
        #[cfg(target_os = "linux")]
        {
            let console = process::terminal(home.logged(process::RUN), Some((reason, b"\x04")));
            let peer = fault::realtime::failure(&listener, drop_stream);
            let (out, ()) = fault::bounded(async { tokio::join!(console, peer) }).await;
            out.failure(reason);
            home.failure_records(2, "Brain", kind, None);
            let display = Display::start().await;
            let mut daemon = Resident::start(&home, &display).await;
            let client = process::run(home.command(process::RUN));
            let peer = fault::realtime::failure(&listener, drop_stream);
            let (out, ()) = fault::bounded(async { tokio::join!(client, peer) }).await;
            daemon.failure(&out, kind).await;
            daemon.stop().await;
            home.failure_records(3, "Brain", kind, None);
        }
        no_requests(listener);
    }
}

#[tokio::test]
async fn realtime_pointing_jpeg_measurements() {
    fault::realtime::matrix().await;
}
