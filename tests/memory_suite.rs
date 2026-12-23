use deskdive::config::{MemoryProfileId, MemoryStore};
use std::{fs, io};

#[path = "models_motor_fixtures.rs"]
pub mod fixture;
#[path = "control_support.rs"]
pub mod support;

#[test]
fn editor_commits_a_private_copy_and_removes_it_after_saving() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    let mut draft = None;
    let saved = store
        .edit_with(|path| {
            assert_ne!(path, store.path());
            assert_eq!(path.parent(), store.path().parent());
            assert_eq!(fs::read_to_string(path)?, "original");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
            }
            draft = Some(path.to_owned());
            fs::write(path, "updated")?;
            assert_eq!(fs::read_to_string(store.path())?, "original");
            Ok(())
        })
        .unwrap();
    assert_ne!(saved.revision, initial.revision);
    assert_eq!(saved.text, "updated");
    assert!(store.load().unwrap() == saved);
    assert!(!draft.unwrap().exists());
}

#[test]
fn unchanged_editor_does_not_create_a_missing_profile_or_rewrite_an_existing_one() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store.load().unwrap();
    let unchanged = store.edit_with(|_| Ok(())).unwrap();
    assert!(!store.path().exists());
    assert!(unchanged == initial);
    let saved = store.replace(initial.revision, "same").unwrap();
    let mut draft = None;
    let unchanged = store
        .edit_with(|path| {
            draft = Some(path.to_owned());
            fs::write(path, "same")
        })
        .unwrap();
    assert!(unchanged == saved);
    assert!(store.load().unwrap() == saved);
    assert!(!draft.unwrap().exists());
}

#[test]
fn editor_conflict_preserves_the_live_file_and_reports_the_draft_path() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    let mut draft = None;
    let error = store
        .edit_with(|path| {
            draft = Some(path.to_owned());
            fs::write(path, "my edits")?;
            store.replace(initial.revision, "concurrent edit")?;
            Ok(())
        })
        .err()
        .unwrap();
    let draft = draft.unwrap();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert!(error.to_string().contains(&draft.display().to_string()));
    assert_eq!(store.load().unwrap().text, "concurrent edit");
    assert_eq!(fs::read_to_string(draft).unwrap(), "my edits");
}

#[test]
fn editor_keeps_validated_draft_when_live_path_becomes_unreadable() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let mut draft = None;
    let error = store
        .edit_with(|path| {
            draft = Some(path.to_owned());
            fs::write(path, "my edits")?;
            fs::create_dir(store.path())
        })
        .err()
        .unwrap();
    let draft = draft.unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains(&draft.display().to_string()));
    assert_eq!(fs::read_to_string(draft).unwrap(), "my edits");
}

#[cfg(unix)]
#[test]
fn editor_command_checks_exit_status_and_passes_the_draft_as_one_argument() {
    let root = tempfile::tempdir().unwrap();
    let store =
        MemoryStore::new(root.path().join("config with spaces"), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    let script = root.path().join("editor");
    fs::write(
        &script,
        r#"
        printf '%s' "$2" > "$0.path"
        printf '%s' updated > "$2" || exit 1
        exit "$1"
    "#,
    )
    .unwrap();
    let result = store.edit_in_editor(&format!("sh {} 9", script.display()));
    assert!(result.is_err());
    assert!(store.load().unwrap() == initial);
    let draft = fs::read_to_string(script.with_extension("path")).unwrap();
    assert!(!std::path::Path::new(&draft).exists());
    let saved = store
        .edit_in_editor(&format!("sh {} 0", script.display()))
        .unwrap();
    assert_eq!(saved.text, "updated");
    assert!(store.load().unwrap() == saved);
}

#[test]
fn memory_rejects_private_keys_and_credential_values_but_allows_prose() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let revision = store.load().unwrap().revision;
    for text in [
        "-----BEGIN PRIVATE KEY-----",
        "-----begin RSA private key-----",
        "Authorization: Basic abc123",
        "Authorization=Basic example",
        "token=example",
        r#"{"TOKEN": "example"}"#,
        "auth_token=example",
        "AUTH_TOKEN: example",
        "Bearer abc123",
        "请求头：bEaReR abc123",
        "password=example",
        "Passwd : example",
        "PassPhrase=example",
        "secret: example",
        "api_key: example",
        "apiKey=example",
        "access_token=example",
        "refresh_token:example",
        "private_key = example",
        r#"{"client_secret": "example"}"#,
    ] {
        let error = store.replace(revision, text).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains(text));
    }
    let prose = concat!(
        "Use a password manager. Keep the API key secret.\nPassword:  \nNo credentials.\n",
        "The torchbearer leads the parade.\n",
        "Authorization=  \nauth_token: ''\n",
        r#"{"api_key":""}"#,
    );
    assert_eq!(store.replace(revision, prose).unwrap().text, prose);
}

#[test]
fn editor_discards_invalid_drafts_without_overwriting_memory() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    for text in [
        "token=sk-test-secret".into(),
        "界".repeat(1501),
        "bad\0text".into(),
    ] {
        let mut draft = None;
        let result = store.edit_with(|path| {
            draft = Some(path.to_owned());
            fs::write(path, &text)
        });
        let error = result.err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains(&text));
        assert!(!draft.unwrap().exists());
        assert!(store.load().unwrap() == initial);
    }
    let removed = store.edit_with(|path| fs::remove_file(path));
    assert_eq!(removed.err().unwrap().kind(), io::ErrorKind::NotFound);
    assert!(store.load().unwrap() == initial);
}

#[cfg(unix)]
#[test]
fn editor_rechecks_links_and_permissions_after_the_editor_returns() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let initial = store
        .replace(store.load().unwrap().revision, "original")
        .unwrap();
    for change in ["symlink", "hardlink", "public"] {
        let mut draft = None;
        let result = store.edit_with(|path| {
            draft = Some(path.to_owned());
            if change == "public" {
                return fs::set_permissions(path, fs::Permissions::from_mode(0o644));
            }
            fs::remove_file(path)?;
            if change == "symlink" {
                symlink(store.path(), path)
            } else {
                fs::hard_link(store.path(), path)
            }
        });
        assert_eq!(
            result.err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!draft.unwrap().exists());
        assert!(store.load().unwrap() == initial);
    }
}

#[test]
fn editor_cannot_overwrite_an_external_edit() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &MemoryProfileId::default()).unwrap();
    let initial = store.load().unwrap();
    assert!(initial.text.is_empty());
    let saved = store.replace(initial.revision, &"界".repeat(1500)).unwrap();
    assert_eq!(store.load().unwrap().text, saved.text);
    std::fs::write(store.path(), "external").unwrap();
    assert!(store.replace(saved.revision, "stale").is_err());
    let current = store.load().unwrap();
    assert_eq!(current.text, "external");
    assert!(store.replace(current.revision, &"界".repeat(1501)).is_err());
    assert!(
        store
            .replace(current.revision, "token=sk-test-secret")
            .is_err()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            store.path().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[cfg(unix)]
#[test]
fn memory_reuses_legacy_locks_but_rejects_symlinked_locks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let lock = store.path().with_extension("md.lock");
    store.load().unwrap();
    assert_eq!(lock.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
    let revision = store.load().unwrap().revision;
    store.replace(revision, "original").unwrap();
    fs::remove_file(&lock).unwrap();
    symlink(store.path(), &lock).unwrap();
    assert_eq!(
        store.load().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_to_string(store.path()).unwrap(), "original");
}

#[cfg(unix)]
#[test]
fn refuses_links_at_each_memory_boundary() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(dir.path(), &Default::default()).unwrap();
    let root = dir.path().join("memory");
    symlink(outside.path(), &root).unwrap();
    assert!(store.load().is_err());
    assert_eq!(outside.path().read_dir().unwrap().count(), 0);
    std::fs::remove_file(&root).unwrap();
    let initial = store.load().unwrap();
    symlink(outside.path().join("data"), store.path()).unwrap();
    assert!(store.replace(initial.revision, "no").is_err());
    assert!(store.load().is_err());
}

#[test]
fn compacted_outcomes_preserve_completion_before_evicting_objectives() {
    use deskdive::models::brain::history::{EpochRotationReason, SessionMemory};
    let mut session = SessionMemory::default();
    session.append("objective".into());
    session.append(format!("you: done {}", "x".repeat(1900)));
    session.append("interrupted".into());
    assert_eq!(
        session.append("界".repeat(200)),
        Some(EpochRotationReason::Compaction)
    );
    assert_eq!(&session.recent_lines()[..2], ["objective", "you: done"]);
}

#[test]
fn only_one_editor_can_commit_the_same_revision() {
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let revision = store.load().unwrap().revision;
    std::thread::scope(|scope| {
        let left = scope.spawn(|| store.replace(revision, "left"));
        let right = scope.spawn(|| store.replace(revision, "right"));
        let results = [left.join().unwrap(), right.join().unwrap()];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        let winner = results.into_iter().find_map(Result::ok).unwrap();
        assert!(store.load().unwrap() == winner);
    });
}

#[cfg(unix)]
#[test]
fn external_memory_must_still_be_private_and_safe_to_load() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(root.path(), &Default::default()).unwrap();
    let revision = store.load().unwrap().revision;
    store.replace(revision, "private").unwrap();
    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.load().is_err());
    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    for text in ["token: ghp_example".to_string(), "a".repeat(1501)] {
        std::fs::write(store.path(), text).unwrap();
        assert!(store.load().is_err());
    }
}

#[test]
fn cache_hints_are_opt_in_and_keep_provider_settings_separate() {
    use deskdive::{config::ProviderCacheConfig, models::brain::history::CacheHint};
    assert!(ProviderCacheConfig::default().hints().is_empty());
    let cache = ProviderCacheConfig {
        prompt_cache_key: Some("project".into()),
        anthropic_breakpoint: Some(true),
        gemini_prefix: Some(true),
        ..Default::default()
    };
    assert_eq!(
        cache.hints(),
        [
            CacheHint::OpenAiPromptCache {
                key: "project".into()
            },
            CacheHint::AnthropicBreakpoint,
            CacheHint::GeminiPrefix,
        ]
    );
}

#[test]
fn session_context_retains_pins_and_typed_outcomes_across_220_mixed_commits() {
    use deskdive::{
        context::{BudgetAction, SessionContext, TaskRecord},
        control::{
            DispatchDisposition, Effect, ExecutionEpoch, ExecutionMode, ProposalOrigin,
            RefusalCode, StepRef, VerificationDisposition,
        },
        desktop::ObservationRef,
        models::{
            CapabilityRole,
            brain::history::{AnchorKind, SessionMemory},
        },
    };
    let mut context = SessionContext::default();
    context
        .pin(AnchorKind::Constraint, "keep the draft")
        .unwrap();
    context.set_objective(1, "first objective");
    let step = StepRef {
        origin: ProposalOrigin {
            session_id: "continuity".into(),
            epoch: ExecutionEpoch(2),
            generation_id: 3,
            turn_id: 1,
        },
        proposal_id: 4,
        step_index: 0,
    };
    let observation = |id: u64| ObservationRef {
        surface_id: 9,
        observation_id: id.try_into().unwrap(),
    };
    let mut dispatch = TaskRecord::new(step.clone(), Effect::DesktopInput);
    dispatch.dispatch = Some(DispatchDisposition::Partial);
    dispatch.refusal = Some(RefusalCode::StaleTarget);
    dispatch.evidence.dispatched_against = Some(observation(10));
    context.record_task(dispatch);
    let mut evictions = 0;
    for id in 1..=220 {
        if id == 110 {
            context.set_objective(id, "second objective");
            context.retire_objective(1);
            let mut verification = TaskRecord::new(step.clone(), Effect::DesktopInput);
            verification.verification = Some(VerificationDisposition::Contradicted);
            verification.evidence.observed_after = Some(observation(11));
            context.record_task(verification);
        }
        let event = format!("event-{id:03} {}", "界".repeat(48));
        let (user, answer) = match id % 3 {
            0 => (event.as_str(), ""),
            1 => (event.as_str(), "completed"),
            _ => ("", event.as_str()),
        };
        let action = context.commit_turn(id, user, answer);
        assert!(!action.requires_socket_rotation());
        evictions += u64::from(action == BudgetAction::LocalEviction);
        assert!(context.conversation.summary().chars().count() <= SessionMemory::MAX_CHARS);
        assert!(
            context
                .conversation
                .summary()
                .contains(&format!("event-{id:03}"))
        );
    }
    assert!(evictions > 0);
    assert_eq!(context.local_evictions, evictions);
    assert_eq!(context.objective.as_ref().unwrap().turn_id, 110);
    assert_eq!(context.tasks.len(), 1);
    let task = &context.tasks[0];
    assert_eq!(task.step, step);
    assert_eq!(task.dispatch, Some(DispatchDisposition::Partial));
    assert_eq!(
        task.verification,
        Some(VerificationDisposition::Contradicted)
    );
    assert_eq!(task.evidence.dispatched_against, Some(observation(10)));
    assert_eq!(task.evidence.observed_after, Some(observation(11)));
    assert_eq!(task.refusal, Some(RefusalCode::StaleTarget));

    let brain = context.handover(CapabilityRole::Brain, ExecutionMode::Standard);
    assert_eq!(brain.live.objective.as_deref(), Some("second objective"));
    assert_eq!(
        brain.live.pins.entries(),
        &[(AnchorKind::Constraint, "keep the draft".into())]
    );
    assert!(brain.snapshot.anchors.entries().is_empty());
    assert!(!brain.snapshot.summary.contains("event-001"));
    assert!(brain.snapshot.summary.contains("event-220"));
    assert_eq!(brain.live.tasks[0].dispatch, task.dispatch);
    assert_eq!(brain.live.tasks[0].verification, task.verification);
    let decider = context.handover(CapabilityRole::Decide, ExecutionMode::Standard);
    assert_eq!(
        decider.snapshot.summary,
        context.decider_projection().join("\n")
    );
    assert!(context.decider_projection().len() <= SessionMemory::FOLD_EVENTS);
    for role in [
        CapabilityRole::Speech,
        CapabilityRole::Motor,
        CapabilityRole::Verify,
    ] {
        let handover = context.handover(role, ExecutionMode::Standard);
        assert!(handover.snapshot.reference_prefix().is_empty());
        assert!(handover.live.tasks.is_empty() && handover.live.objective.is_none());
    }
}

#[test]
fn prompt_epoch_prefix_and_committed_provider_items_are_byte_stable_until_rebuild() {
    use deskdive::{
        context::SessionContext, control::ExecutionMode, models::brain::history::AnchorKind,
    };
    let mut context = SessionContext::default();
    context.commit_turn(1, "seed", "ready");
    let mut projection = context
        .http_projection(ExecutionMode::Standard, 512, 4096)
        .unwrap();
    let epoch = projection.prompt_epoch();
    let prefix = projection.snapshot().reference_prefix().into_bytes();
    let mut expected = Vec::new();
    for id in 2..=12 {
        context.set_objective(id, format!("objective {id}"));
        context
            .pin(AnchorKind::Fact, "temporary reference")
            .unwrap();
        context.commit_turn(id, &format!("turn-{id} {}", "界".repeat(300)), "done");
        let item = format!(r#"["call-b-{id}","call-a-{id}","result-b-{id}","result-a-{id}"]"#)
            .into_bytes();
        projection.prepare(&context, ExecutionMode::Standard);
        assert_eq!(projection.committed(), expected.as_slice());
        projection.append_turn(&context, item.clone());
        expected.push(item);
        context.clear_pin(0).unwrap();
        context.retire_objective(id);
        assert_eq!(projection.prompt_epoch(), epoch);
        assert_eq!(projection.snapshot().reference_prefix().as_bytes(), prefix);
        assert_eq!(projection.committed(), expected.as_slice());
    }
    assert!(context.local_evictions > 0);
    context.commit_turn(13, "high-water turn", "ready");
    projection.append_turn(&context, vec![b'x'; 4096]);
    assert_eq!(projection.prompt_epoch().0, epoch.0 + 1);
    assert!(projection.committed().is_empty());
    assert!(projection.snapshot().summary.contains("high-water turn"));
    assert!(projection.snapshot().summary.len() <= 512);
    assert_ne!(projection.snapshot().reference_prefix().as_bytes(), prefix);
}

#[test]
fn memory_reload_and_both_non_reset_flush_forms_keep_late_commits_once() {
    use deskdive::{
        config::{MemoryRevision, MemorySnapshot},
        context::{BudgetAction, SessionContext},
        control::ExecutionMode,
        models::{CapabilityRole, brain::history::AnchorKind},
    };
    for replacement in [
        "",
        "user: earlier — assistant: ready",
        "user: earlier — assistant: ready\nuser: committed text — assistant: late answer",
    ] {
        let mut context = SessionContext::default();
        context.pin(AnchorKind::Constraint, "keep pinned").unwrap();
        context.commit_turn(1, "earlier", "ready");
        context
            .reload_memory(Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(1),
                text: "old reference".into(),
            }))
            .unwrap();
        context.set_objective(2, "committed text");
        context.begin_flush();
        context
            .reload_memory(Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(2),
                text: "new reference".into(),
            }))
            .unwrap();
        context.commit_turn(2, "committed text", "late answer");
        assert_eq!(
            context.commit_turn(2, "duplicate microphone transcript", ""),
            BudgetAction::Keep
        );
        context.begin_flush();
        context.finish_flush(replacement);
        context.finish_flush(replacement);
        let next = context.handover(CapabilityRole::Brain, ExecutionMode::Standard);
        assert_eq!(
            next.snapshot.summary,
            "user: earlier — assistant: ready\nuser: committed text — assistant: late answer"
        );
        assert_eq!(next.snapshot.memory.unwrap().text, "new reference");
        assert_eq!(
            next.live.pins.entries(),
            &[(AnchorKind::Constraint, "keep pinned".into())]
        );
        assert_eq!(next.live.objective.as_deref(), Some("committed text"));
    }
}

#[tokio::test]
async fn still_receipts_are_metadata_only_and_never_fold_into_memory_or_replay() {
    use deskdive::{
        config::AppConfig,
        control::{CommandOrigin, CommandOutcome, ControlHandle, ControlRuntime, ExecutionMode},
        models::{brain, routing::build_models},
        recording::{FakeRecordingBackend, RecordingController},
        telemetry::JsonlLedger,
    };
    use serde_json::{Value, json};
    use std::{sync::Arc, time::Duration};

    // Exercise real memory loading without changing the test runner's home.
    const CHILD: &str = "DESKDIVE_STILL_TEST_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "still_receipts_are_metadata_only_and_never_fold_into_memory_or_replay",
                "-q",
            ])
            .env(CHILD, home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let root = std::path::PathBuf::from(home);
    assert_eq!(std::env::home_dir().unwrap(), root);
    let mut cfg = AppConfig::default();
    cfg.memory.enabled = true;
    let store = MemoryStore::new(root.join(".config/deskdive"), &cfg.memory.profile).unwrap();
    let reference = store
        .replace(store.load().unwrap().revision, "local reference")
        .unwrap();
    let dir = root.canonicalize().unwrap().join("private-stills");
    fs::create_dir(&dir).unwrap();
    cfg.screenshots.dir = Some(dir.clone());
    let movies = root.join("private-recordings");
    cfg.recording.output_dir = Some(movies.display().to_string());
    let recorder = RecordingController::with_backend(
        cfg.recording.clone(),
        None,
        None,
        Arc::new(FakeRecordingBackend::default().with_audio(true)),
    );
    let ledger = Arc::new(JsonlLedger::new(root.join("ledger")).unwrap());
    let runtime = ControlRuntime {
        telemetry: Some((ledger.clone(), "local".into(), "fixture".into())),
        ..Default::default()
    };

    let call = |id| {
        let tool = json!({
            "id":id, "type":"function", "function":{"name":"save_screenshot","arguments":"{}"}
        });
        json!({"choices":[{"message":{"tool_calls":[tool]},"finish_reason":"tool_calls"}]})
    };
    let done = || json!({"choices":[{"message":{"content":"done"},"finish_reason":"stop"}]});
    let (endpoint, server) = fixture::http(vec![
        call("first"),
        call("again"),
        done(),
        call("next"),
        done(),
        done(),
    ])
    .await;
    let mut models = build_models(&Default::default()).unwrap();
    let profile = fixture::profile("openai-compat", Some(endpoint));
    models.brain = brain::build(&profile, None).unwrap();
    let io = Arc::new(support::Harness::default());
    let h = ControlHandle::start_with_runtime((&cfg).into(), io.clone(), io, None, models, runtime)
        .await
        .unwrap();

    assert!(recorder.start().await.unwrap().is_active());
    for (prompt, files) in [("first view", 1), ("next view", 2)] {
        h.command_with_origin(CommandOrigin::LocalText, prompt.into())
            .await
            .unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), files);
        assert!(recorder.status().is_active());
    }
    #[cfg(unix)]
    for file in fs::read_dir(&dir).unwrap() {
        use std::os::unix::fs::MetadataExt;
        let file = file.unwrap();
        assert_eq!(file.path().extension().unwrap(), "png");
        let meta = file.metadata().unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.nlink(), 1);
    }
    let movie = recorder.stop().await.unwrap();
    assert!(movie.has_audio);
    assert!(std::path::Path::new(&movie.last_file.unwrap()).starts_with(&movies));

    // A mode change forces the next prompt to use folded Session Memory.
    h.set_execution_mode(ExecutionMode::Guide).await.unwrap();
    assert_eq!(
        h.command_with_origin(CommandOrigin::LocalText, "continue".into())
            .await
            .unwrap(),
        CommandOutcome::Completed
    );
    let requests = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    let [initial, saved, refused, next_prompt, next, folded] = requests.as_slice() else {
        panic!("expected three prompts and three receipts");
    };
    assert!(initial.body.to_string().contains("local reference"));
    for (reply, id, payload) in [
        (
            saved,
            "first",
            json!({"status":"still_exported","observation_id":2}),
        ),
        (
            refused,
            "again",
            json!({"status":"failed","reason":"Still export unavailable"}),
        ),
        (
            next,
            "next",
            json!({"status":"still_exported","observation_id":4}),
        ),
    ] {
        // Live Owner context is appended after the provider-ordered items.
        let last = reply.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|message| message["role"] == "tool")
            .unwrap();
        assert_eq!(last["tool_call_id"], id);
        assert_eq!(
            serde_json::from_str::<Value>(last["content"].as_str().unwrap()).unwrap(),
            payload
        );
        assert!(!reply.body.to_string().contains("data:image"));
    }
    let messages = saved.body["messages"].as_array().unwrap();
    let end = messages
        .iter()
        .position(|item| item["tool_call_id"] == "first")
        .unwrap()
        + 1;
    let committed = serde_json::to_vec(&messages[..end]).unwrap();
    for request in [refused, next_prompt, next] {
        let items = request.body["messages"].as_array().unwrap();
        assert_eq!(serde_json::to_vec(&items[..end]).unwrap(), committed);
    }
    let prefix = folded.body["messages"][0]["content"].as_str().unwrap();
    assert_eq!(
        prefix.lines().next().unwrap(),
        r#"Session history: "user: first view — assistant: done\nuser: next view — assistant: done""#
    );
    assert!(prefix.contains("local reference"));
    assert_eq!(store.load().unwrap(), reference);

    // The owner publishes completed-turn telemetry on a blocking worker.
    let records = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let records = ledger.history_records(usize::MAX).unwrap();
            if records.len() >= 3 {
                break records;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(records.len(), 3);
    assert!(records.iter().all(|r| r.steps.steps().is_empty()));
    assert!(
        ledger
            .find_history_steps(records[0].session_id)
            .unwrap()
            .is_none()
    );
    let check_private = |text: &str| {
        for forbidden in [
            "private-stills",
            "private-recordings",
            ".png",
            ".mp4",
            "iVBORw0KGgo",
            "has_audio",
        ] {
            assert!(!text.contains(forbidden), "{forbidden}");
        }
    };
    for request in requests {
        check_private(&request.body.to_string());
    }
    for file in fs::read_dir(ledger.base_dir()).unwrap() {
        check_private(&fs::read_to_string(file.unwrap().path()).unwrap());
    }
}
