use super::*;

#[test]
fn input_limits_exclude_framing_and_never_split_a_request() {
    let mut line = b"abc".to_vec();
    prepare_input(&mut line, false, 3).unwrap();
    assert_eq!(line, b"abc\n");
    prepare_input(&mut line, false, 3).unwrap();
    assert_eq!(line, b"abc\n");
    assert_eq!(
        prepare_input(&mut line, true, 3),
        Err(HelperError::LimitExceeded)
    );
    let mut binary = b"a\nb".to_vec();
    assert_eq!(prepare_input(&mut binary, false, 3), Err(HelperError::Io));
    prepare_input(&mut binary, true, 3).unwrap();
    assert_eq!(binary, b"a\nb");
}

#[test]
fn default_deadlines_and_clear_environment() {
    for kind in [
        HelperKind::SemanticEntry,
        HelperKind::SemanticSnapshot,
        HelperKind::PolicyEvaluator,
        HelperKind::ExternalSurface,
    ] {
        let config = HelperConfig::new(kind, "test".into(), 0, 8);
        let timeout = if kind == HelperKind::ExternalSurface {
            3000
        } else {
            250
        };
        assert_eq!(config.timeout, Duration::from_millis(timeout));
        assert!(config.command().get_envs().all(|(key, _)| matches!(
            key.to_str().unwrap(),
            "SystemRoot"
                | "DISPLAY"
                | "XAUTHORITY"
                | "XDG_RUNTIME_DIR"
                | "WAYLAND_DISPLAY"
                | "DBUS_SESSION_BUS_ADDRESS"
        )));
    }
    assert_eq!(TEARDOWN_GRACE, Duration::from_millis(100));
}

#[tokio::test]
async fn cancelled_and_expired_launch_skip_the_program() {
    let mut config = HelperConfig::new(HelperKind::SemanticEntry, "nonexistent".into(), 0, 0);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        OsSupervisor.spawn(config.clone(), cancel).await,
        Err(HelperError::Cancelled)
    ));
    config.timeout = Duration::ZERO;
    assert!(matches!(
        OsSupervisor.spawn(config, CancellationToken::new()).await,
        Err(HelperError::TimedOut)
    ));
}

#[cfg(unix)]
mod unix {
    use super::*;

    fn shell(script: &str) -> HelperConfig {
        let mut config = HelperConfig::new(HelperKind::PolicyEvaluator, "/bin/sh".into(), 64, 64);
        config.args = vec!["-c".into(), script.into()];
        config
    }

    async fn launch(config: HelperConfig) -> Box<dyn Helper> {
        OsSupervisor
            .spawn(config, CancellationToken::new())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn explicit_arguments_and_no_inherited_secrets() {
        // Run the test binary in a child with a synthetic key so this test never
        // mutates the multithreaded test runner's environment.
        const KEY: &str = "DESKDIVE_TEST_PROVIDER_SECRET";
        if std::env::var_os(KEY).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .env(KEY, "test-value")
                .args([
                    "--exact",
                    "subprocess::tests::unix::explicit_arguments_and_no_inherited_secrets",
                ])
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let mut config = shell(r#"printf '%s\n' "${DESKDIVE_TEST_PROVIDER_SECRET-unset} $1""#);
        config.args.extend(["sh".into(), "$(echo expanded)".into()]);
        assert_eq!(
            launch(config).await.receive().await.unwrap(),
            b"unset $(echo expanded)"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn even_inheritable_descriptors_are_closed_at_exec() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let file = std::fs::File::open("/dev/null").unwrap();
        // F_DUPFD deliberately clears CLOEXEC on the new descriptor.
        let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 64) };
        assert!(fd >= 64);
        let _owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut config = shell(r#"test ! -e "/proc/self/fd/$1" && echo closed"#);
        config.args.extend(["sh".into(), fd.to_string().into()]);
        assert_eq!(launch(config).await.receive().await.unwrap(), b"closed");
    }

    #[tokio::test]
    async fn single_line_round_trip_and_limits() {
        let mut config = shell("cat");
        config.max_input_bytes = 4;
        config.max_output_bytes = 4;
        let helper = launch(config.clone()).await;
        helper.send(b"test".to_vec()).await.unwrap();
        assert_eq!(helper.receive().await.unwrap(), b"test");
        assert_eq!(
            launch(config).await.send(b"longer".to_vec()).await,
            Err(HelperError::LimitExceeded)
        );
        let mut config = shell("printf 'excess'");
        config.max_output_bytes = 5;
        assert_eq!(
            launch(config).await.receive().await,
            Err(HelperError::LimitExceeded)
        );
    }

    #[tokio::test]
    async fn evaluator_rejects_trailing_records() {
        for script in [
            "printf 'allow\ndeny\n'",
            "echo allow; sleep 0.02; echo deny",
            "echo allow; sleep 0.02; (sleep 1; echo deny) & exit 0",
        ] {
            assert!(launch(shell(script)).await.receive().await.is_err());
        }
    }

    #[tokio::test]
    async fn stalled_read_and_full_stdin_time_out() {
        let mut config = shell("exec sleep 10");
        config.timeout = Duration::from_millis(70);
        config.max_input_bytes = 2 * 1024 * 1024;
        let stalled = launch(config.clone()).await;
        assert_eq!(stalled.receive().await, Err(HelperError::TimedOut));
        let input = vec![b'x'; config.max_input_bytes];
        assert_eq!(
            launch(config).await.send(input).await,
            Err(HelperError::TimedOut)
        );
    }

    #[tokio::test]
    async fn cancellation_discards_a_queued_reply_without_waiting_for_grace() {
        let token = CancellationToken::new();
        let helper = OsSupervisor
            .spawn(shell("echo late"), token.clone())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        token.cancel();
        assert_eq!(helper.receive().await, Err(HelperError::Cancelled));
    }

    #[tokio::test]
    async fn parent_exit_with_stdout_held_by_descendant() {
        // A length-prefixed startup reply reports both PIDs. The parent
        // exits on our next frame while the descendant ignores TERM.
        let mut config = shell(
            r#"trap '' TERM; sleep 10 &
            printf '\000\000\000\024%010d%010d' "$$" "$!"
            read -r stop; exit 0"#,
        );
        config.kind = HelperKind::ExternalSurface;
        config.timeout = ADAPTER_STARTUP_TIMEOUT;
        let helper = launch(config).await;
        let reply = String::from_utf8(helper.receive().await.unwrap()).unwrap();
        let (parent, descendant) = reply.split_at(10);
        let pids: [i32; 2] = [parent.parse().unwrap(), descendant.parse().unwrap()];
        let start = Instant::now();
        helper.send(vec![b'\n']).await.unwrap();
        assert_eq!(helper.receive().await, Err(HelperError::Exited));
        for pid in pids {
            while unsafe { libc::kill(pid, 0) } == 0 {
                assert!(
                    start.elapsed() < Duration::from_secs(1),
                    "pid {pid} still present"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        }
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn stateless_exit_rejects_late_descendant_output() {
        let helper = launch(shell("(trap '' TERM; sleep 0.05; echo late) & exit 0")).await;
        assert_eq!(helper.receive().await, Err(HelperError::Exited));
    }

    #[tokio::test]
    async fn adapter_echoes_binary_frames_and_rejects_oversized_header() {
        let mut config = shell("exec cat");
        config.kind = HelperKind::ExternalSurface;
        let helper = launch(config).await;
        for bytes in [vec![0, b'\n', 255], vec![], vec![2; 64]] {
            helper.send(bytes.clone()).await.unwrap();
            assert_eq!(helper.receive().await.unwrap(), bytes);
        }
        let mut config = shell(r"printf '\377\377\377\377'; sleep 1");
        config.kind = HelperKind::ExternalSurface;
        assert_eq!(
            launch(config).await.receive().await,
            Err(HelperError::LimitExceeded)
        );
    }
}
