use deskdive::subprocess::{
    ADAPTER_STARTUP_TIMEOUT, HelperConfig, HelperError, HelperKind, OsSupervisor,
    STATELESS_TIMEOUT, Supervisor, TEARDOWN_GRACE,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn helper_deadlines_and_cancelled_launches_preserve_the_public_contract() {
    assert_eq!(STATELESS_TIMEOUT, Duration::from_millis(250));
    assert_eq!(ADAPTER_STARTUP_TIMEOUT, Duration::from_secs(3));
    assert_eq!(TEARDOWN_GRACE, Duration::from_millis(100));
    let dir = tempfile::tempdir().unwrap();
    for kind in [
        HelperKind::SemanticEntry,
        HelperKind::SemanticSnapshot,
        HelperKind::PolicyEvaluator,
        HelperKind::ExternalSurface,
    ] {
        let mut config = HelperConfig::new(kind, dir.path().join("missing-helper"), 64, 64);
        assert_eq!(
            config.timeout,
            if kind == HelperKind::ExternalSurface {
                ADAPTER_STARTUP_TIMEOUT
            } else {
                STATELESS_TIMEOUT
            }
        );
        let token = CancellationToken::new();
        token.cancel();
        assert!(matches!(
            OsSupervisor.spawn(config.clone(), token).await,
            Err(HelperError::Cancelled)
        ));
        config.timeout = Duration::ZERO;
        assert!(matches!(
            OsSupervisor.spawn(config, CancellationToken::new()).await,
            Err(HelperError::TimedOut)
        ));
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use deskdive::subprocess::Helper;
    use std::{io, process::Command};
    use tokio::time::{Instant, sleep, timeout};

    fn shell(kind: HelperKind, script: &str) -> HelperConfig {
        let mut config = HelperConfig::new(kind, "/bin/sh".into(), 64, 64);
        config.args = vec!["-c".into(), script.into()];
        // Real process launches use a generous test deadline. Timeout
        // behavior is exercised separately after the startup handshake.
        config.timeout = Duration::from_secs(3);
        config
    }

    async fn launch(config: HelperConfig) -> Box<dyn Helper> {
        OsSupervisor
            .spawn(config, CancellationToken::new())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn minimal_environment_is_specific_to_each_helper_kind() {
        const TEST: &str = "unix::minimal_environment_is_specific_to_each_helper_kind";
        const CHILD: &str = "DESKDIVE_SUPERVISED_ENV_FIXTURE";
        const DISPLAY_VARS: [&str; 5] = [
            "DISPLAY",
            "XAUTHORITY",
            "XDG_RUNTIME_DIR",
            "WAYLAND_DISPLAY",
            "DBUS_SESSION_BUS_ADDRESS",
        ];
        if std::env::var_os(CHILD).is_none() {
            // Seed synthetic environment values in an isolated test process.
            // No test mutates the environment shared by the other tests.
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .env_clear()
                .env(CHILD, "seed")
                .args(["--exact", TEST, "--test-threads=1", "-q"]);
            for name in DISPLAY_VARS.into_iter().chain([
                "HOME",
                "PATH",
                "SystemRoot",
                "OPENAI_API_KEY",
                "HTTPS_PROXY",
                "SSH_AUTH_SOCK",
            ]) {
                child.env(name, "seed");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }

        let script = r#"
            actual="${DISPLAY-unset}|${XAUTHORITY-unset}|${XDG_RUNTIME_DIR-unset}|${WAYLAND_DISPLAY-unset}|${DBUS_SESSION_BUS_ADDRESS-unset}"
            if [ "$actual" = "$1" ] && [ "$2" = 'literal $(echo expanded)' ] &&
                [ "${DESKDIVE_SUPERVISED_ENV_FIXTURE-unset}" = unset ] &&
                [ "${OPENAI_API_KEY-unset}" = unset ] && [ "${HTTPS_PROXY-unset}" = unset ] &&
                [ "${SSH_AUTH_SOCK-unset}" = unset ] && [ "${HOME-unset}" = unset ] &&
                [ "${SystemRoot-unset}" = unset ] && [ "${PATH-unset}" != seed ]; then
                reply=ok
            else
                reply=no
            fi
            if [ "$3" = adapter ]; then
                printf '\000\000\000\002%s' "$reply"
                read -r stop
            else
                printf '%s\n' "$reply"
            fi
        "#;
        for kind in [
            HelperKind::SemanticEntry,
            HelperKind::SemanticSnapshot,
            HelperKind::PolicyEvaluator,
            HelperKind::ExternalSurface,
        ] {
            let allowed: &[&str] = if cfg!(target_os = "linux") {
                match kind {
                    HelperKind::SemanticEntry | HelperKind::SemanticSnapshot => &[
                        "DISPLAY",
                        "XAUTHORITY",
                        "XDG_RUNTIME_DIR",
                        "DBUS_SESSION_BUS_ADDRESS",
                    ],
                    HelperKind::ExternalSurface => &[
                        "DISPLAY",
                        "XAUTHORITY",
                        "XDG_RUNTIME_DIR",
                        "WAYLAND_DISPLAY",
                    ],
                    HelperKind::PolicyEvaluator => &[],
                }
            } else {
                &[]
            };
            let expected = DISPLAY_VARS
                .iter()
                .map(|name| {
                    if allowed.contains(name) {
                        "seed"
                    } else {
                        "unset"
                    }
                })
                .collect::<Vec<_>>()
                .join("|");
            let mut config = shell(kind, script);
            let framing = if kind == HelperKind::ExternalSurface {
                "adapter"
            } else {
                "line"
            };
            config.args.extend([
                "sh".into(),
                expected.into(),
                "literal $(echo expanded)".into(),
                framing.into(),
            ]);
            let helper = launch(config).await;
            assert_eq!(helper.receive().await.unwrap(), b"ok", "{kind:?}");
            helper.cancel();
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn inheritable_descriptors_do_not_cross_the_helper_boundary() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let file = std::fs::File::open("/dev/null").unwrap();
        // F_DUPFD creates an inheritable duplicate of this test-owned handle.
        let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 64) };
        assert!(fd >= 64);
        // SAFETY: the successful F_DUPFD returned a new descriptor owned by us.
        let _inherited = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut config = shell(
            HelperKind::PolicyEvaluator,
            r#"test ! -e "/proc/self/fd/$1" && printf 'closed\n'"#,
        );
        config.args.extend(["sh".into(), fd.to_string().into()]);
        assert_eq!(launch(config).await.receive().await.unwrap(), b"closed");
    }

    // The leader must be reaped by the supervisor. An orphaned descendant
    // may briefly be a zombie under the system's reaper, but cannot retain
    // stdout or execute anything once it has exited.
    fn gone(pid: libc::pid_t, descendant: bool) -> bool {
        if unsafe { libc::kill(pid, 0) } == -1 {
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
            return true;
        }
        #[cfg(target_os = "linux")]
        if descendant {
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                return stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, rest)| rest.starts_with("Z "));
            }
            return true;
        }
        let _ = descendant;
        false
    }

    #[tokio::test]
    async fn final_shutdown_waits_for_supervised_termination() {
        // Keep the process-wide shutdown isolated from other helper tests.
        const CHILD: &str = "DESKDIVE_TEST_SUPERVISOR_EXIT";
        if std::env::var_os(CHILD).is_none() {
            let out = Command::new(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .args([
                    "--exact",
                    "unix::final_shutdown_waits_for_supervised_termination",
                    "--test-threads=1",
                    "-q",
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                "{out:?}"
            );
            return;
        }
        let helper = launch(shell(
            HelperKind::ExternalSurface,
            r#"trap '' TERM; printf '\000\000\000\012%010d' "$$"; exec sleep 10"#,
        ))
        .await;
        let pid = String::from_utf8(helper.receive().await.unwrap())
            .unwrap()
            .parse()
            .unwrap();
        let start = Instant::now();
        deskdive::subprocess::shutdown();
        assert!(gone(pid, false));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn contained_descendants_cannot_keep_stdout_open_after_exit_cancel_or_timeout() {
        for expected in [
            HelperError::Exited,
            HelperError::Cancelled,
            HelperError::TimedOut,
        ] {
            let mut config = shell(
                HelperKind::ExternalSurface,
                r#"
                trap '' TERM
                sleep 10 &
                printf '\000\000\000\024%010d%010d' "$$" "$!"
                read -r stop
                exit 0
            "#,
            );
            config.timeout = Duration::from_secs(1);
            let token = CancellationToken::new();
            let helper = OsSupervisor.spawn(config, token.clone()).await.unwrap();
            let startup = String::from_utf8(helper.receive().await.unwrap()).unwrap();
            assert_eq!(startup.len(), 20);
            let (leader, descendant) = startup.split_at(10);
            let leader: libc::pid_t = leader.parse().unwrap();
            let descendant: libc::pid_t = descendant.parse().unwrap();
            assert_ne!(leader, descendant);
            assert!(leader > 1 && descendant > 1);
            assert_eq!(unsafe { libc::getpgid(leader) }, leader);
            assert_eq!(unsafe { libc::getpgid(descendant) }, leader);
            assert_ne!(leader, unsafe { libc::getpgrp() });

            #[cfg(target_os = "linux")]
            assert_eq!(
                std::fs::read_link(format!("/proc/{leader}/fd/1")).unwrap(),
                std::fs::read_link(format!("/proc/{descendant}/fd/1")).unwrap()
            );

            match expected {
                HelperError::Exited => helper.send(vec![b'\n']).await.unwrap(),
                HelperError::Cancelled => token.cancel(),
                HelperError::TimedOut => {}
                _ => unreachable!(),
            }
            let result = timeout(Duration::from_secs(2), helper.receive())
                .await
                .unwrap();
            assert_eq!(result, Err(expected));
            assert_eq!(helper.receive().await, Err(expected));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !gone(leader, false) || !gone(descendant, true) {
                assert!(
                    Instant::now() < deadline,
                    "contained helper processes still live after {expected:?}: {leader}, {descendant}"
                );
                sleep(Duration::from_millis(10)).await;
            }
        }
    }

    #[tokio::test]
    async fn evaluator_rejects_complete_output_on_failure_or_with_an_open_writer() {
        for script in [
            "echo pass; exit 1",
            "echo pass; kill -TERM $$",
            "echo pass; sleep 5 & exit 0",
        ] {
            let helper = launch(shell(HelperKind::PolicyEvaluator, script)).await;
            assert_eq!(helper.receive().await, Err(HelperError::Exited), "{script}");
        }
    }

    #[tokio::test]
    async fn a_stateless_helper_rejects_output_from_a_descendant_after_leader_exit() {
        let helper = launch(shell(
            HelperKind::PolicyEvaluator,
            "(sleep 1; printf 'late\\n') & exit 0",
        ))
        .await;
        assert_eq!(
            timeout(Duration::from_millis(750), helper.receive())
                .await
                .unwrap(),
            Err(HelperError::Exited)
        );
    }

    #[tokio::test]
    async fn supervised_binary_frames_are_bounded_and_cancellation_invalidates_queued_replies() {
        let mut config = HelperConfig::new(HelperKind::ExternalSurface, "/bin/cat".into(), 4, 4);
        config.timeout = Duration::from_secs(2);
        let helper = launch(config.clone()).await;
        let bytes = vec![0, b'\n', 255, 1];
        assert!(!helper.send_if(vec![42], Box::new(|| false)).await.unwrap());
        helper.send(bytes.clone()).await.unwrap();
        assert_eq!(helper.receive().await.unwrap(), bytes);
        assert_eq!(
            helper.send(vec![0; 5]).await,
            Err(HelperError::LimitExceeded)
        );
        assert_eq!(helper.receive().await, Err(HelperError::LimitExceeded));

        let helper = launch(config).await;
        helper.send(vec![1, 2, 3]).await.unwrap();
        helper.cancel();
        assert_eq!(helper.receive().await, Err(HelperError::Cancelled));

        let oversized = shell(
            HelperKind::ExternalSurface,
            r"printf '\377\377\377\377'; sleep 1",
        );
        assert_eq!(
            launch(oversized).await.receive().await,
            Err(HelperError::LimitExceeded)
        );
    }
}
