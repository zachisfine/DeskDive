use crossterm::event::KeyCode::{self, Backspace, Char, Down, End, Enter, Esc, Home, Up};
use deskdive::{
    config::{AppConfig, EnvFileStore, PROVIDER_KINDS, QwenRegion, RoleRoute},
    control::{
        ActionPacing, ControlStatus, ExecutionMode, PauseCause, ReviewRejection, SessionState,
    },
    daemon::{
        DaemonIpc, DaemonStatus, InstanceMetadata, IpcRequest, IpcRequest::StatusCurrent,
        IpcResponse, IpcResponse::Status, RuntimeSettings,
    },
    desktop::FakeDesktop,
    i18n::{I18nCatalog, Locale, MsgKey},
    overlay::{FakeOverlay, HudOptions, OverlayShape, PillState},
    recording::{RecordingErrorCode, RecordingState, RecordingStatus},
    telemetry::{HistoryRecord, UsageSummary, history::*},
    tui::*,
};
use ratatui::{Terminal, backend::TestBackend};
use std::{fs, io};
use unicode_width::UnicodeWidthStr;
fn screen(term: &Terminal<TestBackend>) -> String {
    let b = term.backend().buffer();
    (0..b.area.height)
        .map(|y| {
            let mut x = 0;
            let mut text = String::new();
            while x < b.area.width {
                let symbol = b[(x, y)].symbol();
                text.push_str(symbol);
                x += symbol.width().max(1) as u16;
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n")
}
#[tokio::test(start_paused = true)]
async fn probe_draws_then_clears() {
    let desktop = FakeDesktop::new();
    let overlay = FakeOverlay::new();
    let check = deskdive::cli::dispatch_self_check(&desktop, &overlay);
    let inspect = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let s = overlay.scene().unwrap();
        assert_eq!(s.pill, PillState::Ready);
        assert!(matches!(
            s.shapes.as_slice(),
            [OverlayShape::Arrow { .. }, OverlayShape::Label { .. }]
        ));
    };
    let (result, _) = tokio::join!(check, inspect);
    let report = result.unwrap();
    assert!(report.hud_visible && report.captured);
    assert_eq!(desktop.observations().len(), 1);
    assert!(overlay.scene().unwrap().shapes.is_empty());
    assert!(desktop.recorded().is_empty());
}
#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_display_check() {
    if std::env::var_os("DISPLAY").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        let result =
            deskdive::diagnostics::run_local_self_check(&AppConfig::default(), Default::default())
                .await
                .unwrap();
        assert!(result.captured && result.hud_visible);
    }
}
struct Accepted;
impl DaemonIpc for Accepted {
    fn request(&self, _: IpcRequest) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
        Box::pin(async { Ok(IpcResponse::Accepted) })
    }
}

fn draw(app: &Console, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| app.render(f)).unwrap();
    for cell in term.backend().buffer().content() {
        use ratatui::style::Color;
        assert_eq!(cell.bg, Color::Reset);
        if app.display.no_color || app.display.ascii {
            assert_eq!(cell.fg, Color::Reset)
        }
    }
    let rendered = screen(&term);
    assert!(rendered.lines().all(|l| l.width() == w as usize));
    assert!(!rendered.contains(['□', '�', '┐', '└', '`']));
    for banned in [
        "--",
        "os error",
        "workspace_id",
        "text_input_tokens",
        "Some(",
        "MissingEnv",
        "{count}",
        "{ms}",
        "{application}",
    ] {
        assert!(!rendered.contains(banned), "{rendered}")
    }
    if app.display.ascii {
        assert!(
            rendered
                .lines()
                .all(|line| line.bytes().all(|b| (0x20..=0x7e).contains(&b)))
        )
    }
    rendered
}
fn fixture(cfg: &str) -> (tempfile::TempDir, std::path::PathBuf, Console) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("separate");
    fs::create_dir(&path).unwrap();
    let path = path.join("settings.toml");
    fs::write(&path, format!("# keep this\nversion = 1\n[routing]\n{cfg}")).unwrap();
    let mut app = Console::open(
        &path,
        root.path(),
        AppConfig::from_file(&path).unwrap(),
        &HudOptions::default(),
    );
    app.display = Display::default();
    app.receive(&IpcRequest::Status, Err(io::Error::from_raw_os_error(2)));
    (root, path, app)
}
fn keys(a: &mut Console, sequence: &[KeyCode]) {
    for &k in sequence {
        assert_eq!(a.handle(k), Action::None, "{k:?}")
    }
}
fn type_text(a: &mut Console, s: &str) {
    for ch in s.chars() {
        assert_eq!(a.handle(Char(ch)), Action::None)
    }
}
fn erase(a: &mut Console) {
    a.handle(End);
    for _ in 0..128 {
        a.handle(Backspace);
    }
}
fn history_record(id: uuid::Uuid, ms: u64) -> HistoryRecord {
    HistoryRecord {
        timestamp_ms: ms,
        session_id: id,
        generation_id: 0,
        turn_id: 1,
        state: SessionState::Ready,
        elapsed_ms: 12,
        steps: vec![HistoryStep {
            version: HistoryVersion::V1,
            action: HistoryAction::Click,
            descriptor: HistoryDescriptor::Point([0.1, 0.2].try_into().unwrap()),
            display_ref: 0,
            offset_ms: 1,
            disposition: HistoryDisposition::Verified,
            confirmed: true,
            dry_run: false,
        }]
        .try_into()
        .unwrap(),
    }
}
fn connected(app: &mut Console, nonce: uuid::Uuid, revision: u64, locale: Locale) {
    let status = DaemonStatus {
        prompt_report: true,
        still_export: None,
        session: ControlStatus {
            supervision: None,
            state: SessionState::Ready,
            session_id: String::new(),
            generation_id: 0,
            scene_revision: 0,
            observation_id: None,
            next_seq: 0,
            review_id: None,
            execution_epoch: Default::default(),
            grant_owner: None,
            pause_cause: None,
            error_pause: false,
        },
        grant_owner: None,
        settings: RuntimeSettings {
            revision,
            locale,
            ..Default::default()
        },
        active_route: Some("Studio / model".into()),
        watch: Default::default(),
        active_jobs: 0,
        permission_pending: false,
        instance: Some(InstanceMetadata {
            pid: 42,
            nonce,
            protocol_version: 2,
        }),
        recording: Default::default(),
        voice_device: Default::default(),
    };
    app.receive(&StatusCurrent, Ok(Status(status)))
}
#[test]
fn terminal_matrix() {
    let mut counts = [0; 3];
    let mut breakpoints = [0; 3];
    let (_dir, _path, mut app) =
        fixture("brain='studio'\n[providers.studio]\nkind='ollama'\nmodel='测试値'\n");
    app.history = vec![history_record(uuid::Uuid::new_v4(), 12345)];
    for (style, count) in counts.iter_mut().enumerate() {
        app.display = Display {
            ascii: style == 2,
            no_color: style == 1,
            palette: Palette::Dark,
        };
        for locale in Locale::ALL {
            app.settings.locale = locale;
            let c = I18nCatalog::new(locale);
            let t = |k| {
                if style == 2 {
                    c.ascii_text(k)
                } else {
                    c.text(k)
                }
            };
            for (tab, (body, key, hint)) in Tab::ALL.into_iter().zip([
                (MsgKey::LiveStopped, "Tab", MsgKey::TuiNextView),
                (MsgKey::ModelsRoles, "Enter", MsgKey::TuiDetails),
                (MsgKey::ActivityVerified, "Enter", MsgKey::TuiDetails),
                (MsgKey::TabSettings, "Enter", MsgKey::TuiSelect),
            ]) {
                app.tab = tab;
                for (w, h) in [(120, 32), (80, 24), (60, 24), (79, 24), (119, 24)] {
                    let text = draw(&app, w, h);
                    let mut lines = text.lines();
                    let header = lines.next().unwrap();
                    assert!(lines.next().unwrap().trim().is_empty());
                    let titles = if w < 80 {
                        [
                            MsgKey::TabLiveCompact,
                            MsgKey::TabModelsCompact,
                            MsgKey::TabActivityCompact,
                            MsgKey::TabSystemCompact,
                        ]
                    } else {
                        [
                            MsgKey::TabLive,
                            MsgKey::TabModels,
                            MsgKey::TabActivity,
                            MsgKey::TabSystem,
                        ]
                    };
                    for (i, title) in titles.into_iter().enumerate() {
                        if w < 80 {
                            assert!(t(title).width() <= 10);
                            if locale == Locale::Ru && style != 2 {
                                assert_eq!(t(title), ["Сеанс", "Модели", "Журнал", "Система"][i]);
                            }
                            if locale == Locale::De {
                                let expected = if style == 2 {
                                    ["Live", "Modelle", "Aktivitaet", "System"][i]
                                } else {
                                    ["Live", "Modelle", "Aktivität", "System"][i]
                                };
                                assert_eq!(t(title), expected);
                            }
                        }
                        let item = format!("{} {}", i + 1, t(title));
                        assert!(header.contains(&item), "{text}");
                        assert_eq!(
                            header.contains(&format!("[{item}]")),
                            i == tab as usize,
                            "{text}"
                        );
                    }
                    let footer = lines.next_back().unwrap().trim();
                    assert!(footer.starts_with(&format!("{key} {}", t(hint))), "{text}");
                    let rows = lines.collect::<Vec<_>>();
                    assert!(rows.iter().any(|line| line.contains(t(body))), "{text}");
                    match tab {
                        Tab::Live => {
                            assert!(
                                text.contains(&format!("[s] {}", t(MsgKey::LiveStart))),
                                "{text}"
                            );
                            assert!(text.contains(t(MsgKey::RecUnavailable)), "{text}");
                        }
                        Tab::Models => {
                            assert!(rows[1].contains("> studio"), "{text}");
                            assert!(
                                rows[1..=2]
                                    .iter()
                                    .any(|line| line.contains(t(MsgKey::ModelsKeyless))),
                                "{text}"
                            );
                            // Detail starts at column 35 or 45. Below 80 only the list fits.
                            let start = rows[0]
                                .split_once("studio")
                                .map(|(left, _)| left.width() + 1);
                            let detail = match w {
                                60 | 79 => None,
                                80 => Some(35),
                                _ => Some(45),
                            };
                            assert_eq!(start, detail, "{w}x{h}\n{text}");
                        }
                        Tab::Activity => {
                            assert!(text.contains("> 00:00:12"), "{text}");
                            assert!(
                                text.contains(&t(MsgKey::ActivitySteps).replace("{count}", "1")),
                                "{text}"
                            );
                            assert!(text.contains("12 ms"), "{text}");
                        }
                        Tab::System => {
                            let language = if app.display.ascii {
                                locale.ascii_name()
                            } else {
                                locale.native_name()
                            };
                            assert!(
                                rows[2].contains(&format!("> l   {}", t(MsgKey::PanelLanguage))),
                                "{text}"
                            );
                            assert!(rows[2].trim_end().ends_with(language), "{text}");
                        }
                    }
                    if matches!(w, 79 | 119) {
                        breakpoints[style] += 1
                    } else {
                        *count += 1
                    }
                }
            }
        }
    }
    assert_eq!(counts, [96; 3]);
    assert_eq!(breakpoints, [64; 3]);
    assert_eq!(
        counts.iter().sum::<usize>() + breakpoints.iter().sum::<usize>(),
        480
    );
}

#[test]
fn hud_monitor_config_and_cli_override_are_independent_of_capture() {
    use clap::Parser;
    use deskdive::{cli::Cli, control::ControlConfig};

    let (_dir, path, _) =
        fixture("[control]\nmonitor_id='capture'\n[ui]\nhud_monitor='operator'\n");
    let app = AppConfig::from_file(&path).unwrap();
    assert_eq!(app.control.monitor_id.as_deref(), Some("capture"));
    assert_eq!(app.ui.hud_monitor.as_deref(), Some("operator"));
    let cli = Cli::try_parse_from(["deskdive", "--hud", "auto", "mcp"]).unwrap();
    assert_eq!(cli.hud.as_deref(), Some("auto"));
    assert_eq!(
        cli.hud_options(&app).monitor_id.as_deref(),
        Some("operator")
    );
    let override_cli = Cli::try_parse_from([
        "deskdive",
        "mcp",
        "--hud-monitor",
        "secondary",
        "--hud=auto",
    ])
    .unwrap();
    assert_eq!(
        override_cli.hud_options(&app).monitor_id.as_deref(),
        Some("secondary")
    );
    assert_eq!(
        ControlConfig::from(&app).capture.monitor_id.as_deref(),
        Some("capture")
    );
    let mut fallback = app.clone();
    fallback.ui.hud_monitor = None;
    assert_eq!(
        cli.hud_options(&fallback).monitor_id.as_deref(),
        Some("capture")
    );
    fallback.control.monitor_id = None;
    assert_eq!(cli.hud_options(&fallback).monitor_id, None);
    assert_eq!(
        override_cli.hud_options(&fallback).monitor_id.as_deref(),
        Some("secondary")
    );
    assert!(ControlConfig::from(&fallback).capture.monitor_id.is_none());
    assert!(Cli::try_parse_from(["deskdive", "--hud-monitor=", "mcp"]).is_err());
    assert!(Cli::try_parse_from(["deskdive", "--hud", "always", "mcp"]).is_err());
    assert!(AppConfig::from_toml_str("version=1\n[ui]\nhud_monitor=' '").is_err());
}

#[test]
fn live_supervision_discloses_hud_availability_and_acknowledged_frame_sharing_in_all_locales() {
    use MsgKey::*;
    use deskdive::{
        control::{
            HoldState, PolicyRestriction, SupervisionStatus, SurfaceKind,
            policy::{ReviewReason, ReviewSource},
        },
        overlay::FrameTapState,
    };
    assert_eq!(MsgKey::ALL.len(), 446);
    assert_eq!(
        Locale::ALL.map(Locale::tag),
        ["en", "zh-CN", "ja", "ko", "es", "pt-BR", "ru", "de"]
    );
    let (_dir, _path, mut app) = fixture("");
    for locale in Locale::ALL {
        connected(&mut app, uuid::Uuid::new_v4(), 1, locale);
        let mut status = app.status.clone().unwrap();
        let catalog = I18nCatalog::new(locale);
        for ascii in [false, true] {
            app.display.ascii = ascii;
            let t = |key| {
                if ascii {
                    catalog.ascii_text(key)
                } else {
                    catalog.text(key)
                }
            };
            for (visible, confirmation, frame_tap, expected) in [
                (true, true, FrameTapState::Disabled, vec![]),
                (true, true, FrameTapState::Available, vec![]),
                (true, true, FrameTapState::Sharing, vec![FrameTapSharing]),
                (true, true, FrameTapState::Revoked, vec![FrameTapRevoked]),
                (
                    false,
                    false,
                    FrameTapState::Revoked,
                    vec![FrameTapRevoked, HudAutoHidden],
                ),
                (
                    true,
                    false,
                    FrameTapState::Disabled,
                    vec![ConfirmationUnavailable],
                ),
                (true, true, FrameTapState::Disabled, vec![]),
            ] {
                status.session.supervision = Some(SupervisionStatus {
                    surface: SurfaceKind::Native,
                    external_working: false,
                    hold: HoldState::Free,
                    hud_visible: visible,
                    confirmation_available: confirmation,
                    frame_tap,
                    companion: Default::default(),
                    companion_connected: false,
                    speech_gate: None,
                    policy_reason: None,
                });
                app.receive(&StatusCurrent, Ok(Status(status.clone())));
                let text = draw(&app, 120, 32);
                for key in [
                    FrameTapSharing,
                    FrameTapRevoked,
                    HudAutoHidden,
                    ConfirmationUnavailable,
                ] {
                    assert_eq!(
                        text.lines().any(|line| line.trim() == t(key)),
                        expected.contains(&key),
                        "{locale:?}, {ascii}, {key:?}\n{text}"
                    );
                }
                assert!(text.contains(t(RecOff)), "{text}");
            }
            let mut review = status.clone();
            review.session.state = SessionState::Reviewing;
            let reasons = [
                (
                    ReviewSource::EntryEvidence,
                    ReviewReason::UnknownFocus,
                    ReviewUnknownFocus,
                ),
                (
                    ReviewSource::LocalPolicy,
                    ReviewReason::ActionRestricted,
                    PolicyReviewActionRestricted,
                ),
                (
                    ReviewSource::ExternalEvaluator,
                    ReviewReason::EvaluatorRequested,
                    PolicyReviewEvaluatorRequested,
                ),
            ];
            for (source, reason, expected) in reasons {
                let details = review.session.supervision.as_mut().unwrap();
                details.policy_reason = Some(PolicyRestriction::RequireReview { source, reason });
                assert_eq!(details.messages().next(), Some(expected));
                app.receive(&StatusCurrent, Ok(Status(review.clone())));
                let text = draw(&app, 120, 32);
                assert_eq!(
                    text.lines()
                        .filter(|line| line.trim() == t(StatusReviewing))
                        .count(),
                    1
                );
                for (_, _, key) in reasons {
                    let label = t(key).replace(
                        "{application}",
                        &format!("[{}]", t(DoctorDetailUnavailable)),
                    );
                    assert_eq!(
                        text.lines().any(|line| line.trim() == label),
                        key == expected,
                        "{locale:?}, {ascii}, {reason:?}, {key:?}\n{text}"
                    );
                }
            }
        }
    }
}

#[test]
fn german_models_keeps_the_api_key_status_inline_in_wide_panes() {
    let (_dir, _path, mut app) = fixture(
        "[providers.shared]\nkind='openai-compat'\nendpoint='http://127.0.0.1:18999/v1'\napi_key_env='DESKDIVE_TUI_SUITE_MISSING'\n",
    );
    app.settings.locale = Locale::De;
    app.tab = Tab::Models;
    for (w, h) in [(120, 32), (119, 24)] {
        let text = draw(&app, w, h);
        assert!(text.contains("API-Schlüssel   Fehlt"), "{w}x{h}\n{text}");
    }
    assert!(draw(&app, 80, 24).contains("Endpunkt     http://"));
    keys(&mut app, &[Enter]);
    assert!(draw(&app, 60, 24).contains("Endpunkt     http://"));
}

#[test]
fn live_pause_reasons_follow_the_current_session_only() {
    use MsgKey::*;
    use ReviewRejection::*;

    let (_dir, _path, mut app) = fixture("");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::De);
    let mut data = app.status.clone().unwrap();
    data.session.state = SessionState::Paused;
    data.session.session_id = "private-session".into();
    let reasons = [
        (PauseCause::PhysicalTakeover, PausePhysicalInput),
        (PauseCause::ExternalInput, PauseExternalInput),
        (PauseCause::MonitorLost, PauseMonitorLost),
        (PauseCause::NoProgress, PauseNoProgress),
        (PauseCause::Review(FocusChanged), ReviewFocusChanged),
        (PauseCause::Review(DisplayChanged), ReviewDisplayChanged),
        (PauseCause::Review(TargetChanged), ReviewTargetChanged),
        (
            PauseCause::Review(EvidenceUnavailable),
            ReviewEvidenceUnavailable,
        ),
        (PauseCause::Review(Expired), ReviewExpired),
        (PauseCause::Review(Withdrawn), ReviewWithdrawn),
        (PauseCause::Review(AuthorityLost), ReviewAuthorityLost),
        (PauseCause::Review(EntryBlocked), ReviewEntryBlocked),
    ];
    let de = I18nCatalog::new(Locale::De);
    for ascii in [false, true] {
        app.display.ascii = ascii;
        let t = |k| if ascii { de.ascii_text(k) } else { de.text(k) };
        let mut stop_row = None;
        for (cause, key) in reasons {
            data.session.pause_cause = Some(cause);
            app.receive(&StatusCurrent, Ok(Status(data.clone())));
            let text = draw(&app, 79, 24);
            assert!(text.lines().any(|line| line.trim() == t(key)), "{text}");
            assert!(text.contains(t(StatusPaused)));
            assert!(text.contains(&format!("[x] {}", t(BtnStop))));
            assert!(!text.contains("private-session"));
            let compact = draw(&app, 60, 24);
            let row = compact
                .lines()
                .position(|line| line.contains("[x]"))
                .unwrap();
            assert_eq!(row, *stop_row.get_or_insert(row), "{compact}");
            assert!(
                compact.contains(&format!("|| {}", t(StatusPaused))),
                "{compact}"
            );
            assert_eq!(app.handle(Char('x')), Action::Request(IpcRequest::Stop));
        }
        for cause in [Some(PauseCause::Operator), None] {
            data.session.pause_cause = cause;
            app.receive(&StatusCurrent, Ok(Status(data.clone())));
            let text = draw(&app, 60, 24);
            let key = if cause.is_some() {
                StatusPaused
            } else {
                StatusPausedShort
            };
            assert_eq!(text.matches(t(key)).count(), 1);
            assert!(!text.contains(t(ReviewEntryBlocked)));
            assert_eq!(app.handle(Char('r')), Action::Request(IpcRequest::Resume));
        }
        data.session.error_pause = true;
        app.receive(&StatusCurrent, Ok(Status(data.clone())));
        assert!(draw(&app, 79, 24).contains(t(StatusPausedError)));
        data.session.error_pause = false;
    }
    data.session.state = SessionState::Ready;
    data.session.pause_cause = Some(PauseCause::Review(Expired));
    data.settings.revision += 1;
    app.receive(&StatusCurrent, Ok(Status(data.clone())));
    data.settings.revision -= 1;
    data.session.state = SessionState::Paused;
    app.receive(&StatusCurrent, Ok(Status(data)));
    let ready = draw(&app, 60, 24);
    assert!(ready.contains(de.ascii_text(StatusReady)));
    assert!(!ready.contains(de.ascii_text(ReviewExpired)));
    assert_eq!(app.handle(Char('r')), Action::None);
}

#[test]
fn still_notices_are_passive_localized_and_end_with_the_snapshot() {
    use MsgKey::*;
    use deskdive::control::StillExportNotice as Notice;
    let (_dir, _path, mut app) = fixture("[screenshots]\ndir='private-stills'\n");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::De);
    let mut data = app.status.clone().unwrap();
    data.recording.state = RecordingState::ProtectedPaused;
    data.recording.elapsed_secs = Some(84);
    let de = I18nCatalog::new(Locale::De);
    for (state, notice, key) in [
        (
            SessionState::Reviewing,
            Notice::Reviewing,
            ReviewStillExport,
        ),
        (SessionState::Running, Notice::Saving, StillExportSaving),
        (SessionState::Ready, Notice::Saved, StillExportSaved),
        (SessionState::Ready, Notice::Failed, StillExportFailed),
        (
            SessionState::Ready,
            Notice::Unavailable,
            StillExportUnavailable,
        ),
    ] {
        data.session.state = state;
        app.receive(&StatusCurrent, Ok(Status(data.clone())));
        // A session state alone carries no evidence of a still request or its outcome.
        app.display.ascii = false;
        assert!(!draw(&app, 79, 24).contains(de.text(key)));
        data.still_export = Some(notice);
        app.receive(&StatusCurrent, Ok(Status(data.clone())));
        assert_eq!(app.notice, Some(key));
        data.still_export = None;
        for ascii in [false, true] {
            app.display.ascii = ascii;
            let t = |k| if ascii { de.ascii_text(k) } else { de.text(k) };
            let compact = draw(&app, 60, 24);
            let text = compact.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(text.matches(t(key)).count(), 1, "{text}");
            assert_eq!(text.contains(t(StillExportSaved)), key == StillExportSaved);
            assert!(!text.contains("private-stills"));
            assert!(
                text.contains(&t(RecActive).replace("{elapsed}", "01:24")),
                "{text}"
            );
            assert!(text.contains(t(RecProtectedPaused)), "{text}");
            assert!(text.contains(&format!("[x] {}", t(BtnStop))), "{text}");
        }
        app.receive(&StatusCurrent, Ok(Status(data.clone())));
        assert!(!draw(&app, 79, 24).contains(de.ascii_text(key)));
        assert_eq!(app.handle(Enter), Action::None);
        assert_eq!(app.handle(Char('x')), Action::Request(IpcRequest::Stop));
    }
}

#[test]
fn watcher_is_passive_and_localized_in_live() {
    use deskdive::daemon::WatchState;
    let (_dir, _path, mut app) = fixture("");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::Ru);
    let ru = I18nCatalog::new(Locale::Ru);
    assert!(!draw(&app, 60, 24).contains(ru.text(MsgKey::WatchRow)));
    for (state, key) in [
        (WatchState::Idle, MsgKey::WatchIdle),
        (WatchState::Watching, MsgKey::WatchActive),
        (WatchState::Matched, MsgKey::WatchMatched),
        (WatchState::LocalOnly, MsgKey::WatchLocalOnly),
        (WatchState::Unavailable, MsgKey::WatchUnavailable),
    ] {
        let mut data = app.status.clone().unwrap();
        data.watch.state = state;
        data.watch.condition = Some("private condition".into());
        app.receive(&IpcRequest::Status, Ok(IpcResponse::Status(data)));
        for ascii in [false, true] {
            app.display.ascii = ascii;
            let text = draw(&app, 60, 24);
            let t = |k| if ascii { ru.ascii_text(k) } else { ru.text(k) };
            assert!(
                text.contains(t(MsgKey::WatchRow)) && text.contains(t(key)),
                "{text}"
            );
            assert!(!text.contains("private"));
        }
        assert_eq!(app.tab, Tab::Live);
        assert_eq!(app.notice, None);
        assert_eq!(app.handle(Char('x')), Action::Request(IpcRequest::Stop));
    }
}

#[test]
fn live_and_models_share_one_progress_line_and_a_job_scoped_steer_editor() {
    use deskdive::daemon::{
        JobRef, SteerDelivery, SteerReceipt, UplinkCapabilities, UplinkInfo, UplinkProgressEntry,
        UplinkProgressPage,
    };
    let (_dir, _path, mut app) =
        fixture("[uplinks.codex]\nkind='acp'\nenabled=true\nexecutable='codex'\n");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::En);
    let mut status = app.status.clone().unwrap();
    status.active_jobs = 1;
    app.receive(&IpcRequest::Status, Ok(IpcResponse::Status(status.clone())));
    let job_ref = JobRef(uuid::Uuid::new_v4());
    let list = |job| {
        IpcResponse::Uplinks(vec![UplinkInfo {
            name: "codex".into(),
            kind: deskdive::config::UplinkKind::Acp,
            active_job: Some(job),
            permission_pending: false,
            capabilities: UplinkCapabilities {
                progress: true,
                steer: true,
                ..Default::default()
            },
        }])
    };
    app.receive(&IpcRequest::UplinkList, Ok(list(job_ref)));
    let read = |after_seq| IpcRequest::UplinkProgress {
        job_ref,
        after_seq,
        limit: Some(32),
    };
    let progress = |entries| {
        IpcResponse::UplinkProgress(UplinkProgressPage {
            job_ref,
            entries,
            next_cursor: 2,
            finished: false,
        })
    };
    app.receive(
        &read(0),
        Ok(progress(vec![
            UplinkProgressEntry {
                seq: 1,
                timestamp_ms: 1,
                message: "obsolete".into(),
            },
            UplinkProgressEntry {
                seq: 2,
                timestamp_ms: 2,
                message: format!("current\nstep {} hidden", "字".repeat(1000)),
            },
        ])),
    );
    app.receive(&read(2), Ok(progress(vec![])));
    let catalog = I18nCatalog::new(Locale::En);
    for (tab, delivery, message) in [
        (Tab::Live, SteerDelivery::Queued, MsgKey::UplinkSteerQueued),
        (
            Tab::Models,
            SteerDelivery::Forwarded,
            MsgKey::UplinkSteerForwarded,
        ),
    ] {
        if tab == Tab::Models {
            keys(&mut app, &[Char('2'), End]);
        }
        for width in [60, 79, 80, 119, 120] {
            let text = draw(&app, width, 24);
            assert_eq!(text.matches("current step").count(), 1, "{text}");
            assert!(!text.contains("obsolete") && !text.contains("hidden"));
            assert!(text.contains(catalog.text(MsgKey::UplinkSteer)));
        }
        keys(&mut app, &[Enter, Char('q'), Char('1'), Char('x')]);
        app.paste(" go");
        app.receive(&IpcRequest::Status, Ok(IpcResponse::Status(status.clone())));
        app.receive(&IpcRequest::UplinkList, Ok(list(job_ref)));
        assert!(draw(&app, 60, 24).contains("q1x go_"));
        assert_eq!(app.tab, tab);
        let steer = IpcRequest::UplinkSteer {
            job_ref,
            text: "q1x go".into(),
        };
        assert_eq!(app.handle(Enter), Action::Request(steer.clone()));
        assert_eq!(app.handle(Enter), Action::None);
        app.receive(
            &steer,
            Ok(IpcResponse::Steered(SteerReceipt { job_ref, delivery })),
        );
        assert!(draw(&app, 60, 24).contains(catalog.text(message)));
    }
    for (failure, key) in [
        (Err(io::ErrorKind::TimedOut.into()), MsgKey::TuiTimedOut),
        (
            Ok(IpcResponse::Error {
                code: "steer_timeout".into(),
                message:
                    "Steering timed out. Delivery unknown. Check job progress before retrying."
                        .into(),
            }),
            MsgKey::TuiTimedOut,
        ),
        (
            Ok(IpcResponse::Error {
                code: "unavailable".into(),
                message: "private".into(),
            }),
            MsgKey::UplinkSteerFailed,
        ),
    ] {
        keys(&mut app, &[Enter, Char('a')]);
        let Action::Request(req) = app.handle(Enter) else {
            panic!()
        };
        app.receive(&req, failure);
        assert_eq!(app.notice, Some(key));
        app.receive(&IpcRequest::UplinkList, Ok(list(job_ref)));
        keys(&mut app, &[Enter, Esc]);
    }
    keys(&mut app, &[Enter, Char('z')]);
    app.receive(
        &IpcRequest::UplinkList,
        Ok(list(JobRef(uuid::Uuid::new_v4()))),
    );
    assert!(!draw(&app, 60, 24).contains("current step"));
    assert_eq!(app.handle(Enter), Action::None);
    assert!(!draw(&app, 60, 24).contains("z_"));
}

#[test]
fn live_recording_uses_acknowledged_status_and_localized_notices() {
    let (_dir, _path, mut app) = fixture("");
    assert_eq!(app.handle(Char('v')), Action::None);
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::Ru);
    let ru = I18nCatalog::new(Locale::Ru);
    let off = draw(&app, 60, 24);
    assert!(off.contains(ru.text(MsgKey::RecRow)));
    assert!(off.contains(ru.text(MsgKey::RecOff)));
    assert_eq!(
        app.handle(Char('v')),
        Action::Request(IpcRequest::RecordStart)
    );
    let mut rec = RecordingStatus {
        state: RecordingState::Recording,
        elapsed_secs: Some(84),
        output_dir: Some("/tmp/Ёж".into()),
        ..Default::default()
    };
    app.receive(
        &IpcRequest::RecordStart,
        Ok(IpcResponse::Recording(rec.clone())),
    );
    let active = draw(&app, 60, 24);
    assert!(active.contains("REC 01:24 · /tmp/Ёж"), "{active}");
    assert!(active.contains(ru.text(MsgKey::RecNoticeStarted)));
    let mut refresh = app.status.clone().unwrap();
    refresh.recording.state = RecordingState::ProtectedPaused;
    app.receive(&IpcRequest::Status, Ok(IpcResponse::Status(refresh)));
    let paused = draw(&app, 60, 24);
    assert!(paused.contains(ru.text(MsgKey::RecProtectedPaused)));
    assert!(!paused.contains(ru.text(MsgKey::RecNoticeStarted)));
    assert_eq!(
        app.handle(Char('v')),
        Action::Request(IpcRequest::RecordStop)
    );
    rec.state = RecordingState::ProtectedPaused;
    app.receive(
        &IpcRequest::RecordStatus,
        Ok(IpcResponse::Recording(rec.clone())),
    );
    assert!(draw(&app, 60, 24).contains(ru.text(MsgKey::RecProtectedPaused)));
    app.display.ascii = true;
    assert!(draw(&app, 60, 24).contains("REC 01:24"));
    app.display.ascii = false;
    app.receive(
        &IpcRequest::RecordStop,
        Ok(IpcResponse::Recording(Default::default())),
    );
    assert!(draw(&app, 60, 24).contains(ru.text(MsgKey::RecNoticeStopped)));
    rec.state = RecordingState::Unavailable;
    rec.error_code = Some(RecordingErrorCode::NoFfmpeg);
    rec.error_detail = Some("private-error".into());
    app.receive(
        &IpcRequest::RecordStatus,
        Ok(IpcResponse::Recording(rec.clone())),
    );
    assert_eq!(app.handle(Char('v')), Action::None);
    let unavailable = draw(&app, 60, 24);
    assert!(unavailable.contains(ru.text(MsgKey::RecUnavailable)));
    assert!(unavailable.contains(ru.text(MsgKey::RecNoFfmpeg)));
    assert!(!unavailable.contains("private-error"));
    rec.state = RecordingState::Failed;
    rec.error_code = Some(RecordingErrorCode::DiskFull);
    app.receive(&IpcRequest::RecordStart, Ok(IpcResponse::Recording(rec)));
    assert!(draw(&app, 60, 24).contains(ru.text(MsgKey::RecDiskFull)));
    assert_eq!(
        app.handle(Char('v')),
        Action::Request(IpcRequest::RecordStart)
    );
}
#[test]
fn recording_preferences_edit_persist_and_keep_the_draft_across_ipc() {
    let (_dir, path, mut app) = fixture("");
    let nonce = uuid::Uuid::new_v4();
    let ru = I18nCatalog::new(Locale::Ru);
    connected(&mut app, nonce, 1, Locale::Ru);
    keys(&mut app, &[Char('4'), Home, Down, Down, Down, Down, Enter]);
    let settings = draw(&app, 60, 24);
    for key in [
        MsgKey::RecDir,
        MsgKey::RecIncludeHud,
        MsgKey::RecDiskLimit,
        MsgKey::RecDiskLimitOff,
    ] {
        assert!(settings.contains(ru.text(key)), "{settings}");
    }
    keys(&mut app, &[Enter]);
    app.paste("/tmp/Ёж 123");
    connected(&mut app, nonce, 2, Locale::Ru);
    app.receive(
        &IpcRequest::RecordStatus,
        Ok(IpcResponse::Recording(Default::default())),
    );
    assert!(draw(&app, 60, 24).contains("/tmp/Ёж 123_"));
    keys(
        &mut app,
        &[Enter, Down, Enter, Down, Enter, Char('0'), Enter],
    );
    assert_eq!(app.notice, Some(MsgKey::TuiSaveFailed));
    let saved = || AppConfig::from_file(&path).unwrap().recording;
    assert_eq!(saved().max_disk_mb, None);
    keys(
        &mut app,
        &[Backspace, Char('5'), Char('1'), Char('2'), Enter],
    );
    assert_eq!(app.notice, Some(MsgKey::TuiSaved));
    assert_eq!(saved().output_dir.as_deref(), Some("/tmp/Ёж 123"));
    assert!(!saved().include_hud);
    assert_eq!(saved().max_disk_mb, Some(512));
    assert!(fs::read_to_string(&path).unwrap().contains("# keep this"));
    let settings = draw(&app, 60, 24);
    assert!(settings.contains("512") && settings.contains("без автоудаления"));
    app.display.ascii = true;
    assert!(draw(&app, 60, 24).contains("512"));
    keys(&mut app, &[Enter]);
    erase(&mut app);
    type_text(&mut app, "Off");
    keys(&mut app, &[Enter]);
    assert_eq!(saved().max_disk_mb, None);
    keys(&mut app, &[Enter, Char('3'), Char('2'), Char('1'), Enter]);
    keys(
        &mut app,
        &[Enter, Backspace, Backspace, Backspace, Enter, Home, Enter],
    );
    erase(&mut app);
    keys(&mut app, &[Esc, Enter]);
    assert_eq!(saved().output_dir.as_deref(), Some("/tmp/Ёж 123"));
    erase(&mut app);
    keys(&mut app, &[Enter, Esc, Char('1')]);
    assert_eq!(app.tab, Tab::Live);
    assert_eq!(saved().output_dir, None);
    assert_eq!(saved().max_disk_mb, None);
}

#[test]
fn wizard_non_destructive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let store = EnvFileStore::new(dir.path().join("env"));
    assert!(detect_config(&path).unwrap().is_none());
    let mut wizard = Wizard::new(dir.path());
    assert_eq!(wizard.handle(Char('h')), WizardAction::SelfCheck);
    wizard.handle(Enter);
    wizard.handle(End);
    assert_eq!(wizard.handle(Enter), WizardAction::Continue);
    assert_eq!(wizard.step, Step::Mode);
    wizard.handle(Esc);
    assert_eq!(wizard.step, Step::Model);
    wizard.handle(Esc);
    assert_eq!(wizard.step, Step::Language);
    wizard.handle(Enter);
    wizard.handle(End);
    wizard.handle(Enter);
    fs::write(&path, "[invalid").unwrap();
    assert_eq!(
        detect_config(&path).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(wizard.save(&path, &store).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "[invalid");
    assert!(!store.path.exists());
}
#[test]
fn wizard_presets_and_custom_round_trip_without_secrets() {
    for preset in [
        Preset::SglangOmni,
        Preset::Ollama,
        Preset::DashScope(QwenRegion::Beijing),
        Preset::DashScope(QwenRegion::Singapore),
        Preset::DeepSeek,
        Preset::OpenAI,
        Preset::Anthropic,
        Preset::Gemini,
        Preset::GeminiHttp,
        Preset::Custom,
        Preset::Acp("codex-acp".into()),
        Preset::Skip,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let env = EnvFileStore::new(dir.path().join("env"));
        let mut w = Wizard::new(dir.path());
        assert_eq!(w.locale, Locale::detect_system());
        w.locale = Locale::En;
        if preset == Preset::Skip {
            w.handle(End);
            assert_eq!(w.locale, Locale::De);
        }
        w.presets = vec![preset.clone()];
        w.handle(Enter);
        w.handle(Enter);
        let secret = "test-private-value";
        if w.step == Step::Model {
            if preset == Preset::Custom {
                w.handle(Enter);
            }
            for k in [Home, Down, Down] {
                w.handle(k);
            }
            if preset == Preset::Custom {
                w.handle(Enter);
                for _ in 0..50 {
                    w.handle(Backspace);
                }
                for c in "http://localhost:1234/v1".chars() {
                    w.handle(Char(c));
                }
                w.handle(Enter);
            }
            w.handle(Down);
            w.handle(Enter);
            for _ in 0..70 {
                w.handle(Backspace);
            }
            for c in "Model42".chars() {
                w.handle(Char(c));
            }
            w.handle(Enter);
            if preset == Preset::DashScope(QwenRegion::Singapore) {
                for k in [End, Up, Up, Enter, Char('w'), Char('s'), Char('1'), Enter] {
                    w.handle(k);
                }
            }
            if !matches!(preset, Preset::Ollama | Preset::SglangOmni | Preset::Custom) {
                w.handle(End);
                w.handle(Up);
                w.handle(Enter);
                for c in secret.chars() {
                    w.handle(Char(c));
                }
                let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
                term.draw(|f| w.render(f, "")).unwrap();
                assert!(screen(&term).contains("****") || screen(&term).contains("••••"));
                assert!(!screen(&term).contains(secret));
                w.handle(Enter);
            }
            w.handle(End);
            w.handle(Enter);
        }
        assert_eq!(w.step, Step::Mode, "{preset:?} {:?}", w.notice);
        assert_eq!(w.mode, ExecutionMode::Standard);
        w.handle(Char('c'));
        w.handle(Char('c'));
        assert_eq!(w.handle(Enter), WizardAction::Save);
        let cfg = w.save(&path, &env).unwrap();
        assert_eq!(cfg, AppConfig::from_file(&path).unwrap());
        assert_eq!(cfg.ui.locale.as_deref(), Some(w.locale.tag()));
        assert!(cfg.ui.onboarding_completed);
        assert_eq!(cfg.control.pacing, ActionPacing::Calm);
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(secret) && !raw.contains("qwen3:8b") && !raw.contains("gpt-4o-mini"));
        match preset {
            Preset::Skip => assert!(cfg.providers.is_empty()),
            Preset::Acp(_) => assert!(cfg.uplinks["codex-acp"].enabled),
            _ => {
                let p = &cfg.providers[cfg.routing.brain.provider()];
                assert_eq!(p.model.as_deref(), Some("Model42"));
                if let Preset::DashScope(r) = preset {
                    assert_eq!(p.region, Some(r));
                    assert_eq!(cfg.routing.speech.provider(), "passthrough");
                    assert_eq!(
                        p.workspace_id.as_deref(),
                        (r == QwenRegion::Singapore).then_some("ws1")
                    );
                }
                if preset == Preset::Custom {
                    assert_eq!(p.endpoint.as_deref(), Some("http://localhost:1234/v1"))
                }
                if preset == Preset::Anthropic {
                    assert_eq!(p.kind, "anthropic");
                    assert!(env.lookup("ANTHROPIC_API_KEY").unwrap().is_some())
                }
            }
        }
    }
}
#[test]
fn add_edit_delete_every_protocol() {
    for (i, kind) in PROVIDER_KINDS
        .into_iter()
        .chain(["openai-realtime"])
        .enumerate()
    {
        let (_root, path, mut a) = fixture("");
        keys(&mut a, &[Char('2'), Enter]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, Down, Down, Enter]);
        erase(&mut a);
        let ws = matches!(
            kind,
            "gemini-live" | "qwen-omni-realtime" | "vla-msgpack" | "openai-realtime"
        );
        let endpoint = if ws {
            "ws://localhost:1234/api"
        } else {
            "http://localhost:1234/v1"
        };
        type_text(&mut a, endpoint);
        keys(&mut a, &[Enter, Down, Enter]);
        erase(&mut a);
        type_text(&mut a, "model-1");
        keys(&mut a, &[Enter, End, Enter]);
        assert_eq!(
            a.notice,
            Some(MsgKey::TuiSaved),
            "{kind}\n{}",
            draw(&a, 60, 24)
        );
        let cfg = AppConfig::from_file(&path).unwrap();
        let p = &cfg.providers[kind];
        assert_eq!(p.endpoint.as_deref(), Some(endpoint));
        assert_eq!(p.model.as_deref(), Some("model-1"));
        if kind == "sglang-omni" {
            assert_eq!(p.thinking, Some(false))
        }
        if kind == "systemone" {
            assert_eq!(p.protocol.as_deref(), Some("systemone"))
        }
        keys(&mut a, &[Esc, Char('e'), Enter]);
        erase(&mut a);
        type_text(&mut a, "studio");
        keys(&mut a, &[Enter, End, Enter]);
        assert!(
            AppConfig::from_file(&path)
                .unwrap()
                .providers
                .contains_key("studio")
        );
        keys(&mut a, &[Char('d'), Enter]);
        assert!(
            AppConfig::from_file(&path)
                .unwrap()
                .providers
                .contains_key("studio")
        );
        keys(&mut a, &[Char('d'), Down, Enter]);
        assert!(AppConfig::from_file(&path).unwrap().providers.is_empty());
        assert!(fs::read_to_string(path).unwrap().contains("# keep this"));
    }
}
#[test]
fn provider_timeout_is_positive_or_inherited_and_saves_through_the_model_editor() {
    let (_dir, path, mut app) = fixture(
        "brain='studio'\n[providers.studio]\nkind='ollama'\nmodel='abc' # model\nvision_max_edge=900\ntimeout_secs=42 # timeout\n[control]\nmodel_timeout_secs=87 # global\n",
    );
    app.settings.locale = Locale::En;
    keys(&mut app, &[Char('2'), Enter]);
    let detail = draw(&app, 60, 24);
    assert!(
        detail
            .lines()
            .any(|line| line.contains("Wait (s)") && line.contains("42")),
        "{detail}"
    );
    keys(&mut app, &[Esc, Char('e'), End, Up, Up, Enter]);
    for invalid in ["0", "-1", "1.5", "no", "18446744073709551616"] {
        erase(&mut app);
        app.paste(invalid);
        keys(&mut app, &[Enter]);
        assert_eq!(app.notice, Some(MsgKey::TuiSaveFailed));
        assert_eq!(
            AppConfig::from_file(&path).unwrap().providers["studio"].timeout_secs,
            Some(42)
        );
    }
    erase(&mut app);
    app.paste("105");
    keys(&mut app, &[Enter, End, Enter]);
    assert_eq!(app.notice, Some(MsgKey::TuiSaved));
    let disk = fs::read_to_string(&path).unwrap();
    assert!(disk.contains("105 # timeout"), "{disk}");
    assert_eq!(
        AppConfig::from_file(&path).unwrap().providers["studio"].timeout_secs,
        Some(105)
    );
    keys(&mut app, &[Char('e'), End, Up, Up, Enter]);
    erase(&mut app);
    keys(&mut app, &[Enter, End, Enter]);
    let saved = AppConfig::from_file(&path).unwrap();
    assert_eq!(saved.providers["studio"].timeout_secs, None);
    assert_eq!(saved.providers["studio"].vision_max_edge, Some(900));
    assert_eq!(saved.control.model_timeout_secs, Some(87));
    let disk = fs::read_to_string(path).unwrap();
    assert!(disk.contains("# keep this") && disk.contains("# model") && disk.contains("# global"));
    assert!(
        draw(&app, 120, 32)
            .lines()
            .any(|l| l.contains("Wait (s)") && l.contains("Default"))
    );
}

#[test]
fn role_overrides_survive_rename_and_block_referenced_delete() {
    let (_root, path, mut a) = fixture("[providers.studio]\nkind='sglang-omni'\nmodel='a'\n");
    a.handle(Char('2'));
    for (i, role) in ["brain", "decide", "motor", "verify", "speech"]
        .iter()
        .enumerate()
    {
        keys(&mut a, &[Home, Char('b')]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, End, Enter, Enter]);
        type_text(&mut a, role);
        keys(&mut a, &[Enter, Enter]);
        assert_eq!(
            a.notice,
            Some(MsgKey::TuiSaved),
            "{role}\n{}",
            draw(&a, 80, 24)
        );
        assert_eq!(
            a.handle(Char('t')),
            Action::Probe {
                name: "studio".into(),
                role: Some(role.to_string())
            }
        );
    }
    keys(
        &mut a,
        &[Home, Char('e'), Enter, Char('2'), Enter, End, Enter],
    );
    let cfg = AppConfig::from_file(&path).unwrap();
    for (role, route) in cfg.routing.iter() {
        assert_eq!(
            route,
            &RoleRoute::WithModel {
                provider: "studio2".into(),
                model: role.into()
            }
        )
    }
    keys(&mut a, &[Char('d'), Down, Enter, Home, Enter, Enter]);
    let cfg = AppConfig::from_file(path).unwrap();
    assert!(cfg.providers.contains_key("studio2"));
    assert_eq!(cfg.routing.brain.provider(), "disabled")
}
#[test]
fn credentials_never_leave_the_private_store() {
    let (root, path, mut a) =
        fixture("[providers.studio]\nkind='openai-compat'\nendpoint='http://localhost:30000/v1'\n");
    keys(&mut a, &[Char('2')]);
    let store = EnvFileStore::new(root.path().join("env"));
    for secret in ["secret-one", "secret-two"] {
        keys(&mut a, &[Char('k'), Enter]);
        type_text(&mut a, secret);
        let text = draw(&a, 60, 24);
        assert!(!text.contains(secret));
        a.handle(Enter);
        assert_eq!(a.notice, Some(MsgKey::TuiSaved));
        let p = AppConfig::from_file(&path).unwrap().providers["studio"].clone();
        let reference = p.credential_name.unwrap();
        assert_ne!(reference, "OPENAI_API_KEY");
        assert_eq!(store.lookup(&reference).unwrap().unwrap().expose(), secret);
        assert!(!fs::read_to_string(&path).unwrap().contains(secret));
        assert!(!path.parent().unwrap().join("env").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                store.path.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    keys(&mut a, &[Char('k'), Down, Enter, Down, Enter]);
    assert_eq!(a.notice, Some(MsgKey::ModelsKeyRemoved));
    assert!(!fs::read_to_string(store.path).unwrap().contains("secret-"));
}
#[test]
fn status_refresh_keeps_the_draft_and_rebases_after_restart() {
    let (_root, path, mut a) = fixture("[providers.local1]\nkind='ollama'\nmodel='abc'\n");
    assert_eq!(a.connection, Connection::Stopped);
    assert_eq!(a.handle(Char('s')), Action::StartDaemon);
    assert_eq!(a.handle(Char('s')), Action::None);
    let nonce = uuid::Uuid::new_v4();
    connected(&mut a, nonce, 8, Locale::En);
    keys(&mut a, &[Char('2'), Char('e'), Down, Down, Down, Enter]);
    erase(&mut a);
    a.paste("invalid\ninput");
    a.paste("台e\u{301}");
    keys(&mut a, &[Backspace, Char('q'), Char('2')]);
    connected(&mut a, nonce, 10, Locale::Ja);
    connected(&mut a, nonce, 9, Locale::Es);
    assert_eq!(a.settings.locale, Locale::Ja);
    connected(&mut a, nonce, 11, Locale::De);
    assert_eq!(a.settings.locale, Locale::De);
    for w in [60, 120, 79, 119, 80, 60] {
        a.display.ascii = true;
        assert!(draw(&a, w, 24).contains(r"\u{53F0}q2_"));
        a.display.ascii = false;
        assert!(draw(&a, w, 24).contains("台q2_"));
    }
    connected(&mut a, uuid::Uuid::new_v4(), 1, Locale::Ko);
    assert_eq!(a.settings.locale, Locale::Ko);
    keys(&mut a, &[Enter, End, Enter]);
    assert_eq!(a.notice, Some(MsgKey::ModelsNextStart));
    assert_eq!(
        AppConfig::from_file(&path).unwrap().providers["local1"]
            .model
            .as_deref(),
        Some("台q2")
    );
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::TimedOut,
        io::ErrorKind::WouldBlock,
    ] {
        a.receive(&IpcRequest::Status, Err(kind.into()));
        a.handle(Char('1'));
        assert_eq!(a.handle(Char('s')), Action::None);
        assert_eq!(
            a.handle(Char('r')),
            Action::Request(IpcRequest::StatusCurrent)
        );
    }
}
#[tokio::test]
async fn controls_and_replay() {
    let mut a = Console::default();
    connected(&mut a, uuid::Uuid::new_v4(), 2, Locale::En);
    assert_eq!(a.handle(Char('p')), Action::Request(IpcRequest::Pause));
    assert_eq!(a.handle(Char('x')), Action::Request(IpcRequest::Stop));
    keys(&mut a, &[Char('4'), Char('l'), Down]);
    assert!(
        matches!(a.handle(Enter),Action::Request(IpcRequest::UpdateSettings(p)) if p.locale==Some(Locale::ZhCn)&&p.mode.is_none())
    );
    assert_eq!(
        a.handle(Char('x')),
        Action::Request(IpcRequest::ResetSession)
    );
    assert!(matches!(
        a.handle(Char('g')),
        Action::Request(IpcRequest::MemoryRead { .. })
    ));
    keys(&mut a, &[Char('+'), Char('q'), Char('4')]);
    assert!(
        matches!(a.handle(Enter),Action::Request(IpcRequest::MemoryAppend{entry,..}) if entry=="q4")
    );
    keys(&mut a, &[Esc, Esc, Char('3')]);
    let id = uuid::Uuid::new_v4();
    a.history = vec![history_record(id, 123), history_record(id, 99)];
    keys(&mut a, &[End, Enter]);
    assert!(draw(&a, 60, 24).contains("00:00:00.099"));
    let Action::Request(req) = a.handle(Char('r')) else {
        panic!()
    };
    assert_eq!(
        req,
        IpcRequest::ReplayHistory {
            session_id: id,
            timestamp_ms: Some(99)
        }
    );
    assert_ne!(a.notice, Some(MsgKey::ReplayHint));
    for state in [SessionState::Listening, SessionState::Paused] {
        a.status.as_mut().unwrap().session.state = state;
        assert_eq!(a.handle(Char('r')), Action::Request(req.clone()));
    }
    a.status.as_mut().unwrap().permission_pending = true;
    assert_eq!(a.handle(Char('r')), Action::None);
    assert_eq!(a.notice, Some(MsgKey::PanelReplayBusy));
    a.status.as_mut().unwrap().permission_pending = false;
    a.send(&Accepted, req).await.unwrap();
    assert_eq!(a.notice, Some(MsgKey::ReplayHint));
    keys(
        &mut a,
        &[Esc, Esc, KeyCode::Tab, KeyCode::Tab, KeyCode::BackTab],
    );
    assert_eq!(a.tab, Tab::System)
}
#[test]
fn cost_never_masks_unknown() {
    let mut app = Console::default();
    keys(&mut app, &[Char('3'), Char('u')]);
    assert!(draw(&app, 60, 24).contains("No token usage"));
    app.usage = UsageSummary {
        records: 1,
        has_unknown_pricing: true,
        ..Default::default()
    };
    assert!(draw(&app, 60, 24).contains("Unknown"));
    app.usage.known_micro_usd = 1_123_400;
    assert_eq!(cost(&app.usage), "1.1234 USD plus unknown");
    assert_eq!(cost(&UsageSummary::default()), "0 USD");
}
#[test]
fn wizard_title_fits_60x24_across_all_locales() {
    for locale in Locale::ALL {
        for ascii in [false, true] {
            let c = I18nCatalog::new(locale);
            let title = if ascii {
                c.ascii_text(MsgKey::SetupTitle)
            } else {
                c.text(MsgKey::SetupTitle)
            };
            for step in [Step::Language, Step::Model, Step::Mode] {
                let mut w = Wizard::default();
                w.step = step;
                w.locale = locale;
                w.display.ascii = ascii;
                let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
                term.draw(|f| w.render(f, "")).unwrap();
                let text = screen(&term);
                assert!(text.contains(title), "{locale:?} {step:?} truncated title");
                if ascii {
                    assert!(
                        text.lines()
                            .all(|line| line.bytes().all(|b| (0x20..=0x7e).contains(&b)))
                    )
                }
                if step == Step::Language {
                    let name = match (locale, ascii) {
                        (Locale::Ru, true) => "Russian",
                        (Locale::Ru, false) => "Русский",
                        (Locale::De, true) => "German",
                        (Locale::De, false) => "Deutsch",
                        (_, true) => locale.ascii_name(),
                        (_, false) => locale.native_name(),
                    };
                    assert!(text.contains(&format!("> {name}")), "{text}");
                }
            }
        }
    }
}

#[test]
fn new_provider_form_requires_explicit_model_for_generic_protocols() {
    for kind in [
        "openai-compat",
        "openai-responses",
        "anthropic",
        "gemini-http",
        "ollama",
        "openai-transcribe",
        "openai-decisions",
    ] {
        let i = PROVIDER_KINDS.iter().position(|k| *k == kind).unwrap();
        let (_root, _path, mut a) = fixture("");
        keys(&mut a, &[Char('2'), Enter]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, End, Enter]);
        assert_eq!(a.notice, Some(MsgKey::ModelsRequired), "{kind}");
    }
}

#[test]
fn shared_provider_details_show_override_without_fabricating_default_model() {
    let (_root, _path, mut a) = fixture(
        r#"
brain = { provider = "shared", model = "role-brain-model" }
verify = { provider = "shared", model = "role-verify-model" }
[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
"#,
    );
    a.handle(Char('2'));
    let rendered = draw(&a, 100, 28);
    let model_row = rendered
        .lines()
        .find(|line| line.contains("Model ID"))
        .unwrap_or_else(|| panic!("missing Model ID row:\n{rendered}"));
    assert!(model_row.contains("Model override"), "{model_row}");
    assert!(!model_row.contains("deepseek-chat"), "{model_row}");
    assert!(!model_row.contains("gpt-4o-mini"), "{model_row}");
}
