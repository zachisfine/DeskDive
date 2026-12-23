use super::{ConnectOutcome::*, HostKind, connect, disconnect};
use serde_json::{Value, json};
use std::{env, fs, io};

#[test]
fn json_edits_replace_atomically_and_preserve_bom_mode_and_other_settings() {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let exe = env::current_exe().unwrap();
    for host in [HostKind::Antigravity, HostKind::OpenCode] {
        let (mut original, servers, entry) = if host == HostKind::OpenCode {
            (
                json!({"mcp":{"servers":{"custom":{"type":"local","command":["wrapper","mcp"]}}}}),
                "/mcp/servers",
                json!({"type":"local","command":[exe,"mcp"]}),
            )
        } else {
            (
                json!({"mcpServers":{"custom":{"command":"wrapper","args":["mcp"]}}}),
                "/mcpServers",
                json!({"command":exe,"args":["mcp"]}),
            )
        };
        original["env"] = json!({"OPENAI_BASE_URL":"https://private.invalid/v1"});
        let mut registered = original.clone();
        registered.pointer_mut(servers).unwrap()["deskdive"] = entry;

        for prefix in ["\u{feff}", ""] {
            fs::write(&path, format!("{prefix}{original}")).unwrap();
            #[cfg(unix)]
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            for (expected, config) in [
                (Added, &registered),
                (AlreadyConnected, &registered),
                (Removed, &original),
                (AlreadyDisconnected, &original),
            ] {
                #[cfg(unix)]
                let before = fs::metadata(&path).unwrap();
                let outcome = match expected {
                    Added | AlreadyConnected => connect(host, &exe, Some(&path)),
                    Removed | AlreadyDisconnected => disconnect(host, Some(&path)),
                };
                assert_eq!(outcome.unwrap(), expected);
                let raw = fs::read_to_string(&path).unwrap();
                let parsed: Value =
                    serde_json::from_str(raw.strip_prefix(prefix).unwrap()).unwrap();
                assert_eq!(&parsed, config);
                #[cfg(unix)]
                {
                    let after = fs::metadata(&path).unwrap();
                    assert_eq!(after.mode() & 0o777, 0o640);
                    assert_eq!(
                        before.ino() != after.ino(),
                        matches!(expected, Added | Removed)
                    );
                }
            }
        }
    }
}

#[test]
fn malformed_json_after_bom_reports_the_syntax_error_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let raw = "\u{feff}{\n  \"env\": }";
    fs::write(&path, raw).unwrap();
    for host in [HostKind::ClaudeCode, HostKind::OpenCode] {
        for result in [
            connect(host, &env::current_exe().unwrap(), Some(&path)),
            disconnect(host, Some(&path)),
        ] {
            let err = result.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("line 2"), "{err}");
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        }
    }
}

#[test]
fn same_named_wrapper_is_never_overwritten_or_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config");
    let exe = env::current_exe().unwrap();
    let wrapper = dir.path().join(exe.file_name().unwrap());
    let standard = json!({"mcpServers":{"deskdive":{"command":wrapper,"args":["mcp"]}}});
    let opencode =
        json!({"mcp":{"servers":{"deskdive":{"type":"local","command":[wrapper,"mcp"]}}}});
    let codex = format!(
        "[mcp_servers.deskdive]\ncommand = {}\nargs = ['mcp']\n",
        json!(wrapper)
    );
    for (host, raw) in [
        (HostKind::Cursor, format!("\u{feff}{standard}")),
        (HostKind::OpenCode, format!("\u{feff}{opencode}")),
        (HostKind::Codex, codex),
    ] {
        fs::write(&path, &raw).unwrap();
        assert_eq!(connect(host, &exe, Some(&path)).unwrap(), AlreadyConnected);
        assert_eq!(disconnect(host, Some(&path)).unwrap(), AlreadyDisconnected);
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    }
}

#[test]
fn codex_round_trip_preserves_custom_server_and_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let raw = "[env]\nOPENAI_BASE_URL = 'https://private.invalid'\n\n[mcp_servers.custom]\ncommand = 'wrapper'\nargs = ['mcp']\n";
    fs::write(&path, raw).unwrap();
    let exe = env::current_exe().unwrap();
    assert_eq!(connect(HostKind::Codex, &exe, Some(&path)).unwrap(), Added);
    let saved = fs::read_to_string(&path).unwrap();
    let config: toml::Value = toml::from_str(&saved).unwrap();
    assert_eq!(
        config["mcp_servers"]["deskdive"]["command"].as_str(),
        exe.to_str()
    );
    assert!(saved.starts_with(raw));
    assert_eq!(disconnect(HostKind::Codex, Some(&path)).unwrap(), Removed);
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
}

#[test]
fn copilot_path_precedence_and_defaults() {
    use super::copilot_config_path;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    let home = std::env::temp_dir().join("h");
    let cfg = std::env::temp_dir().join("x").join("c.json");
    let ch = std::env::temp_dir().join("ch");
    let default: PathBuf = home.join(".copilot/mcp-config.json");
    let p = |c: Option<&Path>, e: Option<&OsStr>| copilot_config_path(c, e, Some(&home));
    assert_eq!(p(None, None).unwrap(), default);
    assert_eq!(
        p(None, Some(ch.as_os_str())).unwrap(),
        ch.join("mcp-config.json")
    );
    assert_eq!(p(Some(&cfg), Some(ch.as_os_str())).unwrap(), cfg);
    assert_eq!(p(Some(&cfg), Some(OsStr::new("rel"))).unwrap(), cfg);
    for blank in ["", "  \t"] {
        assert_eq!(p(None, Some(OsStr::new(blank))).unwrap(), default);
    }
}

#[test]
fn copilot_host_clap_names() {
    use clap::ValueEnum;
    let v = HostKind::GithubCopilot.to_possible_value().unwrap();
    assert_eq!(v.get_name(), "github-copilot");
    assert!(v.matches("copilot", false));
}

#[cfg(unix)]
#[test]
fn copilot_non_utf8_home_is_not_unset() {
    use super::copilot_config_path;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    let home = std::env::temp_dir().join("h");
    let abs_bad = OsStr::from_bytes(b"/tmp/\xff");
    assert_eq!(
        copilot_config_path(None, Some(abs_bad), Some(&home)).unwrap(),
        Path::new(abs_bad).join("mcp-config.json")
    );
    let rel_bad = OsStr::from_bytes(b"rel\xff");
    assert!(copilot_config_path(None, Some(rel_bad), Some(&home)).is_err());
}

#[test]
fn copilot_path_rejects_relative_home_and_missing_home() {
    use super::copilot_config_path;
    use std::ffi::OsStr;

    let home = std::env::temp_dir().join("h");
    let err = copilot_config_path(None, Some(OsStr::new("rel/dir")), Some(&home)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(copilot_config_path(None, None, None).is_err());
}

#[test]
fn copilot_entry_has_exact_four_fields_and_is_managed() {
    use super::{copilot_entry, is_managed_copilot};

    let exe = env::current_exe().unwrap().to_str().unwrap().to_owned();
    let e = copilot_entry(&exe);
    assert_eq!(
        e,
        json!({"type":"local","command":exe,"args":["mcp"],"tools":["*"]})
    );
    assert!(is_managed_copilot(&e));
}

#[test]
fn copilot_managed_check_is_exact() {
    use super::{copilot_entry, is_managed_copilot};

    let exe = env::current_exe().unwrap().to_str().unwrap().to_owned();
    let abs = |name: &str| std::env::temp_dir().join(name);
    let base = copilot_entry(&exe);
    let mut v = base.clone();
    v["tools"] = json!(["read"]);
    assert!(!is_managed_copilot(&v));
    let mut v = base.clone();
    v["env"] = json!({"A":"b"});
    assert!(!is_managed_copilot(&v));
    let mut v = base.clone();
    v["args"] = json!(["mcp", "--x"]);
    assert!(!is_managed_copilot(&v));
    let mut v = base.clone();
    v["type"] = json!("http");
    assert!(!is_managed_copilot(&v));
    let mut v = base.clone();
    v["command"] = json!("deskdive");
    assert!(!is_managed_copilot(&v));
    let mut v = base.clone();
    v["command"] = json!(abs("other-exe").to_str().unwrap());
    assert!(!is_managed_copilot(&v));
    let mut v = base.clone();
    let other_dir = abs("elsewhere").join(env::current_exe().unwrap().file_name().unwrap());
    v["command"] = json!(other_dir.to_str().unwrap());
    assert!(!is_managed_copilot(&v));
    let mut v = base.clone();
    v["tools"] = json!(["*", "x"]);
    assert!(!is_managed_copilot(&v));
    let mut v = base;
    v.as_object_mut().unwrap().remove("type");
    assert!(!is_managed_copilot(&v));
    assert!(!is_managed_copilot(&json!({"command":exe,"args":["mcp"]})));
}
