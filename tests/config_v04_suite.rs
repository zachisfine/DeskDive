use deskdive::{
    config::{
        AppConfig, CredentialsStore, EnvFileStore, ModelEdit, ProviderConfig, SecretSource,
        SecretValue,
        legacy::to_routing_config,
        migrate::{apply_migration, preview_legacy_toml},
        persist::{save_model_edit, save_runtime_settings_patch},
    },
    daemon::RuntimeSettingsPatch,
    models::{ModelError, ProfileConfig, RoutingConfig},
};
use std::{fs, process::Command, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use url::Url;

// The CLI owns doctor until its library entry point is wired up.
type Error = Box<dyn std::error::Error + Send + Sync>;
#[path = "../src/doctor.rs"]
pub mod doctor;

const LEGACY: &str = r#"# my routing
[routing]
speech = "disabled"
brain = "fast"
motor = "direct"
verify = "os"

# keep this profile
[profiles.fast]
# adapter note
adapter   = 'deepseek-chat' # keep inline
model = 'deepseek-chat'
api_key_env = 'CARGO_PKG_NAME'
thinking = true
reasoning_effort = "low"

[profiles.unused]
adapter = "openai-compat"
endpoint = "http://localhost:8000/v1"
timeout_secs = 45
vision_max_edge = 1568

[verify_roi]
x = -5
y = 6
width = 7
height = 8
"#;

const V05_SETTINGS: &str = r#"# v1 settings
version = 1

[privacy]
excluded_apps = ['com.example.vault', 'org.example.private'] # private applications

[policy]
require_verified_non_protected_entry = true
allowed_apps = ['org.example.editor']
allowed_url_hosts = ['example.test']

[policy.external]
program = 'policy-helper' # explicit program
args = ['--stdio', 'argument with spaces']

[session_events]
enabled = true # local stream

[companion]
enabled = true
allow_prompts = true
voice_gate = true
allow_pointer_hint = true # opt in

[surface]
source = 'external'

[surface.external]
program = 'surface-helper'
args = ['--stdio'] # adapter arguments
allow_control = true
allow_text = true

[control]
max_hold_ms = 1000 # bounded hold
monitor_id = 'capture-display'
pacing = 'fast' # operator preference

[frame_tap]
enabled = true
max_fps = 30 # frame rate ceiling

[voice_output]
enabled = true
endpoint = 'http://127.0.0.1:8080/v1/audio/speech'
model = 'fixture'
voice = 'default'
sample_rate = 24000 # PCM sample rate

[ui]
hud_monitor = 'hud-display' # independent HUD
locale = 'en' # operator language
"#;

#[test]
fn v05_extensions_default_off_and_unversioned_sections_select_v1() {
    use deskdive::config::SurfaceSource;

    for app in [
        AppConfig::default(),
        AppConfig::from_toml_str("version = 1").unwrap(),
        AppConfig::from_toml_str(LEGACY).unwrap(),
    ] {
        assert!(app.privacy.excluded_apps.is_empty());
        assert_eq!(app.policy, Default::default());
        assert!(!app.session_events.enabled);
        assert_eq!(app.companion, Default::default());
        assert_eq!(app.surface.source, SurfaceSource::Native);
        assert!(app.surface.external.is_none());
        assert_eq!(app.control.max_hold_ms, 250);
        assert!(!app.frame_tap.enabled);
        assert_eq!(app.frame_tap.max_fps, 15);
        assert_eq!(app.voice_output, Default::default());
        assert_eq!(app.ui.hud_monitor, None);

        let saved = toml::to_string(&app).unwrap();
        let parsed: toml::Value = toml::from_str(&saved).unwrap();
        for section in [
            "privacy",
            "policy",
            "session_events",
            "companion",
            "surface",
            "frame_tap",
            "voice_output",
        ] {
            assert!(parsed.get(section).is_none(), "{section}");
        }
        assert!(parsed["control"].get("max_hold_ms").is_none());
        assert!(parsed["ui"].get("hud_monitor").is_none());
        assert_eq!(AppConfig::from_toml_str(&saved).unwrap(), app);
    }

    for section in [
        "privacy",
        "policy",
        "session_events",
        "companion",
        "surface",
        "frame_tap",
        "voice_output",
    ] {
        let source = format!("[{section}]\n");
        assert_eq!(
            AppConfig::from_toml_str(&source).unwrap(),
            AppConfig::default()
        );
        assert!(RoutingConfig::from_toml_str(&source).is_ok(), "{section}");
    }

    let app = AppConfig::from_toml_str(
        "[surface]\nsource = 'external'\n[surface.external]\nprogram = 'adapter'\n",
    )
    .unwrap();
    let external = app.surface.external.unwrap();
    assert!(!external.allow_control && !external.allow_text);
    assert!(external.args.is_empty());
}

#[test]
fn v05_settings_round_trip_and_reach_control_config() {
    use deskdive::{config::SurfaceSource, control::ControlConfig};

    let app = AppConfig::from_toml_str(V05_SETTINGS).unwrap();
    assert_eq!(app.version, Some(1));
    assert_eq!(
        app.privacy.excluded_apps,
        ["com.example.vault", "org.example.private"]
    );
    assert!(app.policy.require_verified_non_protected_entry);
    assert_eq!(app.policy.allowed_apps, ["org.example.editor"]);
    assert_eq!(app.policy.allowed_url_hosts, ["example.test"]);
    let policy = app.policy.external.as_ref().unwrap();
    assert_eq!(policy.program, "policy-helper");
    assert_eq!(policy.args, ["--stdio", "argument with spaces"]);
    assert!(app.session_events.enabled);
    assert!(app.companion.enabled);
    assert!(app.companion.allow_prompts);
    assert!(app.companion.voice_gate);
    assert!(app.companion.allow_pointer_hint);
    assert_eq!(app.surface.source, SurfaceSource::External);
    let surface = app.surface.external.as_ref().unwrap();
    assert_eq!(surface.program, "surface-helper");
    assert_eq!(surface.args, ["--stdio"]);
    assert!(surface.allow_control && surface.allow_text);
    assert_eq!(app.control.max_hold_ms, 1000);
    assert_eq!(app.control.monitor_id.as_deref(), Some("capture-display"));
    assert!(app.frame_tap.enabled);
    assert_eq!(app.frame_tap.max_fps, 30);
    assert!(app.voice_output.enabled);
    assert_eq!(
        app.voice_output.endpoint.as_deref(),
        Some("http://127.0.0.1:8080/v1/audio/speech")
    );
    assert_eq!(app.voice_output.model.as_deref(), Some("fixture"));
    assert_eq!(app.voice_output.voice.as_deref(), Some("default"));
    assert_eq!(app.voice_output.sample_rate, Some(24000));
    assert_eq!(app.ui.hud_monitor.as_deref(), Some("hud-display"));

    let saved = toml::to_string(&app).unwrap();
    assert_eq!(AppConfig::from_toml_str(&saved).unwrap(), app);
    assert_eq!(
        AppConfig::from_toml_str(&V05_SETTINGS.replace("version = 1\n", "")).unwrap(),
        app
    );
    let control = ControlConfig::from(&app);
    assert_eq!(control.privacy, app.privacy);
    assert_eq!(control.policy, app.policy);
    assert_eq!(control.session_events, app.session_events);
    assert_eq!(control.companion, app.companion);
    assert_eq!(control.surface, app.surface);
    assert_eq!(control.max_hold_ms, app.control.max_hold_ms);
    assert_eq!(control.frame_tap, app.frame_tap);
    assert_eq!(control.capture.monitor_id, app.control.monitor_id);
}

#[test]
fn v05_settings_reject_unknown_fields_and_invalid_values() {
    for section in [
        "privacy",
        "policy",
        "policy.external",
        "session_events",
        "companion",
        "surface",
        "surface.external",
        "control",
        "frame_tap",
        "voice_output",
        "ui",
    ] {
        let mut source = format!("version = 1\n[{section}]\nunknown_field = true\n");
        if section.ends_with(".external") {
            source.push_str("program = 'helper'\n");
        }
        assert!(
            matches!(
                AppConfig::from_toml_str(&source),
                Err(ModelError::Config(_))
            ),
            "{section}"
        );
        assert!(RoutingConfig::from_toml_str(&source).is_err(), "{section}");
    }
    for invalid in [
        "[privcy]",
        "[privacy]\nexcluded_apps = 'private'",
        "[privacy]\nexcluded_apps = [' ']",
        "[policy]\nallowed_apps = ['']",
        "[policy]\nallowed_url_hosts = [1]",
        "[policy.external]\nargs = ['--stdio']",
        "[policy.external]\nprogram = ' '",
        "[session_events]\nenabled = 'true'",
        "[companion]\nvoice_gate = 1",
        "[surface]\nsource = 'external'",
        "[surface]\nsource = 'unknown'",
        "[surface.external]\nargs = []",
        "[surface.external]\nprogram = 'adapter'\nallow_control = 'true'",
        "[control]\nmax_hold_ms = 0",
        "[control]\nmax_hold_ms = 1001",
        "[frame_tap]\nmax_fps = 0",
        "[frame_tap]\nmax_fps = 31",
        "[voice_output]\nenabled = true",
        "[voice_output]\nendpoint = 'file:///tmp/voice'",
        "[voice_output]\nsample_rate = 0",
        "[ui]\nhud_monitor = ''",
    ] {
        let source = format!("version = 1\n{invalid}\n");
        assert!(
            matches!(
                AppConfig::from_toml_str(&source),
                Err(ModelError::Config(_))
            ),
            "{invalid}"
        );
    }
    let mut app = AppConfig::from_toml_str(V05_SETTINGS).unwrap();
    app.control.max_hold_ms = 1;
    app.frame_tap.max_fps = 1;
    assert_eq!(
        AppConfig::from_toml_str(&toml::to_string(&app).unwrap()).unwrap(),
        app
    );
    app.control.max_hold_ms = 1001;
    assert!(toml::to_string(&app).is_err());
    app.control.max_hold_ms = 250;
    app.privacy.excluded_apps.push(String::new());
    assert!(toml::to_string(&app).is_err());
}

#[test]
fn runtime_edits_preserve_all_v05_sections_and_comments() {
    use deskdive::{control::ActionPacing, i18n::Locale};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, V05_SETTINGS).unwrap();
    let mut expected = AppConfig::from_file(&path).unwrap();
    let patch = RuntimeSettingsPatch {
        pacing: Some(ActionPacing::Calm),
        locale: Some(Locale::De),
        ..Default::default()
    };
    save_runtime_settings_patch(&path, &patch).unwrap();
    expected.control.pacing = ActionPacing::Calm;
    expected.ui.locale = Some("de".into());
    assert_eq!(AppConfig::from_file(&path).unwrap(), expected);
    let edited = V05_SETTINGS
        .replace("pacing = 'fast'", "pacing = \"calm\"")
        .replace("locale = 'en'", "locale = \"de\"");
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);

    let invalid = edited.replace("max_hold_ms = 1000", "max_hold_ms = 1001");
    fs::write(&path, &invalid).unwrap();
    assert!(save_runtime_settings_patch(&path, &patch).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
}

#[test]
fn v1_settings_without_routing_use_all_five_defaults() {
    for source in [
        "version = 1",
        "[ui]\nlocale = 'de'",
        "[control]\nwake_enabled = false",
    ] {
        let app = AppConfig::from_toml_str(source).unwrap();
        assert_eq!(app.version, Some(1));
        assert_eq!(app.routing.speech, "disabled".into());
        assert_eq!(app.routing.brain, "disabled".into());
        assert_eq!(app.routing.decide, "local".into());
        assert_eq!(app.routing.motor, "direct".into());
        assert_eq!(app.routing.verify, "os".into());
    }
    assert!(AppConfig::from_toml_str("version = 1\n[routng]").is_err());
    assert!(AppConfig::from_toml_str("[ui]\nlocle = 'de'").is_err());
}

#[test]
fn tray_only_round_trips_with_all_six_kebab_case_anchors() {
    use deskdive::config::{HudAnchor, HudStyle};

    for (name, anchor) in [
        ("top-left", HudAnchor::TopLeft),
        ("top-right", HudAnchor::TopRight),
        ("middle-left", HudAnchor::MiddleLeft),
        ("middle-right", HudAnchor::MiddleRight),
        ("bottom-left", HudAnchor::BottomLeft),
        ("bottom-right", HudAnchor::BottomRight),
    ] {
        let source = format!("[ui]\nhud_style = 'tray-only'\nhud_anchor = '{name}'");
        let app = AppConfig::from_toml_str(&source).unwrap();
        assert_eq!(app.ui.hud_style, HudStyle::TrayOnly);
        assert_eq!(app.ui.hud_anchor, anchor);
        let saved = toml::to_string(&app).unwrap();
        assert!(saved.contains("hud_style = \"tray-only\""));
        assert!(saved.contains(&format!("hud_anchor = \"{name}\"")));
        assert_eq!(AppConfig::from_toml_str(&saved).unwrap(), app);
    }
}

#[test]
fn screenshots_only_v1_preserves_the_directory_across_serialization_and_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let source = "[screenshots]\ndir = 'stills' # local only\n";
    fs::write(&path, source).unwrap();
    let mut app = AppConfig::from_file(&path).unwrap();
    assert_eq!(app.version, Some(1));
    assert_eq!(app.routing, Default::default());
    assert_eq!(app.screenshots.dir, Some("stills".into()));
    let saved = serde_json::to_value(&app).unwrap();
    assert_eq!(saved.as_object().unwrap().len(), 10);
    assert_eq!(saved["screenshots"]["dir"], "stills");
    assert_eq!(
        AppConfig::from_toml_str(&toml::to_string(&app).unwrap()).unwrap(),
        app
    );
    save_runtime_settings_patch(
        &path,
        &RuntimeSettingsPatch {
            motion_trail: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    app.ui.motion_trail = true;
    assert_eq!(AppConfig::from_file(&path).unwrap(), app);
    assert!(fs::read_to_string(&path).unwrap().contains(source));
    for field in ["dir = ''", "dir = '   '", "path = 'stills'"] {
        assert!(AppConfig::from_toml_str(&format!("[screenshots]\n{field}")).is_err());
    }
}

#[test]
fn shared_provider_overrides_only_the_model() {
    let config = AppConfig::from_file("deskdive.example.toml").unwrap();
    let mut app = config.clone();
    app.providers.get_mut("shared").unwrap().api_key_env =
        Some("DESKDIVE_V04_UNSET_TEST_KEY".into());
    let temp = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(temp.path().join("env"));
    store
        .store("work", &SecretValue::new("file-sentinel"))
        .unwrap();
    let mut models = vec![];
    for role in ["brain", "verify"] {
        let resolved = app.resolve_role(role, &store).unwrap().unwrap();
        assert_eq!(resolved.source, SecretSource::CredentialsFile);
        assert_eq!(resolved.credential.unwrap().expose(), "file-sentinel");
        assert_eq!(resolved.timeout, Duration::from_secs(60));
        assert_eq!(
            resolved.provider.endpoint,
            config.providers["shared"].endpoint
        );
        models.push(resolved.provider.model.unwrap());
    }
    assert_eq!(models, ["deepseek-chat", "deepseek-reasoner"]);
    let runtime = to_routing_config(&app, Some(&store)).unwrap();
    assert_eq!(
        runtime.profiles[&runtime.routing.verify].adapter,
        "deepseek-chat"
    );
    assert_eq!(
        runtime.profiles[&runtime.routing.brain].model.as_ref(),
        Some(&models[0])
    );
    let text = toml::to_string(&app).unwrap();
    assert!(!text.contains("file-sentinel"));
    assert_eq!(AppConfig::from_toml_str(&text).unwrap(), app);
    assert_eq!(app.providers.len(), 1);
}

#[test]
fn all_roles_share_a_keyless_custom_endpoint() {
    let app = AppConfig::from_toml_str(
        r#"version=1
[providers.gateway]
kind="openai-compat"
model="base"
endpoint="http://localhost:9000/v1"
[routing]
speech="gateway"
brain="gateway"
decide={provider="gateway",model="decider"}
motor="gateway"
verify="gateway"
[control]
model_timeout_secs=42
"#,
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(temp.path().join("absent"));
    for role in ["speech", "brain", "decide", "motor", "verify"] {
        let resolved = app.resolve_role(role, &store).unwrap().unwrap();
        assert_eq!(resolved.source, SecretSource::Keyless);
        assert_eq!(resolved.timeout.as_secs(), 42);
        assert_eq!(
            resolved.provider.model.unwrap(),
            if role == "decide" { "decider" } else { "base" }
        );
    }
}

#[test]
fn legacy_file_round_trips_without_an_edit() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("legacy.toml");
    fs::write(&file, LEGACY).unwrap();
    let old = RoutingConfig::from_file(&file).unwrap();
    let app = AppConfig::from_file(&file).unwrap();
    assert_eq!(app.providers["unused"].timeout_secs, Some(45));
    assert_eq!(app.providers["unused"].vision_max_edge, Some(1568));
    assert_eq!(app.routing.decide, "local".into());
    let store = EnvFileStore::new(temp.path().join("missing"));
    let projected = to_routing_config(&app, Some(&store)).unwrap();
    assert_eq!(format!("{old:?}"), format!("{projected:?}"));
    let resolved = app.resolve_role("brain", &store).unwrap().unwrap();
    assert_eq!(
        resolved.provider.endpoint.as_deref(),
        Some(old.profiles["fast"].endpoint_url().unwrap())
    );
    assert_eq!(
        resolved.timeout,
        deskdive::control::ControlConfig::default().model_timeout
    );
    assert_eq!(resolved.source, SecretSource::EnvVar);
    assert_eq!(fs::read_to_string(file).unwrap(), LEGACY);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
fn migration_preserves_comments_and_checks_preview_at_apply() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    fs::write(&file, LEGACY).unwrap();
    let preview = preview_legacy_toml(LEGACY).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), LEGACY);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    for text in [
        "# my routing",
        "# keep this profile",
        "# adapter note",
        "kind   = 'deepseek-chat' # keep inline",
        "[control.verify_roi]",
    ] {
        assert!(preview.toml.contains(text), "{text} in {}", preview.toml);
    }
    assert!(
        preview
            .diff
            .starts_with("--- a/deskdive.toml\n+++ b/deskdive.toml\n@@")
    );
    assert!(preview.diff.contains("-[profiles.fast]"));
    assert!(preview.diff.contains("+[providers.fast]"));
    fs::write(&file, format!("{LEGACY}# concurrent edit\n")).unwrap();
    assert!(apply_migration(&file, &preview).is_err());
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .ends_with("# concurrent edit\n")
    );
    fs::write(&file, LEGACY).unwrap();
    let backup = apply_migration(&file, &preview).unwrap().expect("backup");
    assert_eq!(backup.extension().unwrap(), "bak");
    assert_eq!(fs::read_to_string(backup).unwrap(), LEGACY);
    assert_eq!(fs::read_to_string(file).unwrap(), preview.toml);
}

#[test]
fn applying_an_unchanged_migration_keeps_the_file_and_its_only_backup() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    fs::write(&file, LEGACY).unwrap();
    apply_migration(&file, &preview_legacy_toml(LEGACY).unwrap()).unwrap();
    let migrated = fs::read_to_string(&file).unwrap();
    let preview = preview_legacy_toml(&migrated).unwrap();
    assert!(preview.diff.is_empty());
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(946684800))
        .unwrap();
    let before = fs::metadata(&file).unwrap().modified().unwrap();
    assert_eq!(apply_migration(&file, &preview).unwrap(), None);
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), before);
    assert_eq!(fs::read_to_string(&file).unwrap(), migrated);
    assert_eq!(
        fs::read_dir(dir.path())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "bak")
            })
            .count(),
        1
    );
}

#[test]
fn migration_is_idempotent_and_preserves_named_and_overridden_deciders() {
    let migrated = preview_legacy_toml(LEGACY).unwrap().toml;
    assert_eq!(preview_legacy_toml(&migrated).unwrap().toml, migrated);
    for (route, model) in [
        (r#"{ provider = "shared", model = "risk" }"#, "risk"),
        (r#""shared""#, "base"),
    ] {
        let source = format!(
            r#"version = 1
[routing]
decide = {route} # preserve
brain = {{ provider = "shared", model = "fast" }}
[providers.shared]
kind = "deepseek"
model = "base"
[control]
monitor_id = "secondary"
"#
        );
        let preview = preview_legacy_toml(&source).unwrap();
        assert_eq!(preview.toml, source);
        assert!(preview.diff.is_empty());
        let config = AppConfig::from_toml_str(&preview.toml).unwrap();
        let resolved = config
            .active_provider("decide", &config.routing.decide)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.model.as_deref(), Some(model));
    }
}

#[test]
fn intervention_and_pointing_settings_are_independent_and_opt_in() {
    use deskdive::control::{ControlConfig, UnknownTextFocus};
    for app in [
        AppConfig::default(),
        AppConfig::from_toml_str("version = 1").unwrap(),
        AppConfig::from_toml_str(LEGACY).unwrap(),
    ] {
        let control = ControlConfig::from(&app);
        assert!(!control.interrupt_on_external_input && !control.conversational_pointing);
        assert_eq!(control.unknown_text_focus, UnknownTextFocus::Block);
        assert!(!app.control.wayland_monitor);
        assert!(!app.control.wayland_input);
        assert!(!app.control.wayland_restore_token);
        assert!(!app.ui.share_annotations);
        assert_eq!(app.screenshots.dir, None);
        for provider in app.providers.values() {
            assert!(provider.http_headers.is_empty());
            assert_eq!(provider.transcription_language, None);
        }
    }
    let app = AppConfig::from_toml_str(
        "[routing]\n[control]\nconversational_pointing=true\nwayland_restore_token=true",
    )
    .unwrap();
    assert!(ControlConfig::from(&app).conversational_pointing);
    assert!(app.control.wayland_restore_token);
    assert!(
        !app.control.wayland_monitor
            && !app.control.wayland_input
            && !app.control.interrupt_on_external_input
    );
}

#[test]
fn public_http_metadata_and_language_survive_resolution_but_not_legacy_projection() {
    use deskdive::models::{Catalog, RoutePlan, SpeechPlan};
    let defaults = ProviderConfig::default();
    assert!(defaults.http_headers.is_empty());
    assert_eq!(defaults.transcription_language, None);
    let source = r#"
        [routing]
        speech = "voice"
        [providers.voice]
        kind = "whisper"
        model = "whisper-1"
        transcription_language = "pt-BR"
        [providers.voice.http_headers]
        X-Request-ID = "ba635707-1e3e-4981-b238-672e23518024"
        X-Project = "public-project"
    "#;
    let app = AppConfig::from_toml_str(source).unwrap();
    let SpeechPlan::Remote(route) = RoutePlan::resolve(&app, &Catalog::builtin())
        .unwrap()
        .speech
    else {
        panic!()
    };
    assert_eq!(route.transcription_language.as_deref(), Some("pt-BR"));
    assert_eq!(route.http_headers, app.providers["voice"].http_headers);
    assert_eq!(
        serde_json::to_value(&route.http_headers).unwrap()["x-project"],
        "public-project"
    );
    assert!(!format!("{route:?}").contains("public-project"));
    assert_eq!(
        AppConfig::from_toml_str(&toml::to_string(&app).unwrap()).unwrap(),
        app
    );
    assert!(to_routing_config(&app, None).is_err());
    for invalid in ["", " ", "en--US", "en US", "a/b"] {
        assert!(AppConfig::from_toml_str(&source.replace("pt-BR", invalid)).is_err());
    }
}

#[test]
fn legacy_projection_reports_only_active_provider_options() {
    for (field, value) in [
        ("http_headers", "{ X-Project = 'private-project' }"),
        ("transcription_language", "'pt-BR'"),
    ] {
        // The built-in local Decider does not select a provider named "local".
        let mut app = AppConfig::from_toml_str(&format!(
            "[providers.local]\nkind = 'whisper'\nmodel = 'whisper-1'\n{field} = {value}"
        ))
        .unwrap();
        to_routing_config(&app, None).unwrap();
        app.routing.speech = "local".into();
        let error = to_routing_config(&app, None).unwrap_err().to_string();
        assert!(error.contains(field));
        assert!(!error.contains("private-project") && !error.contains("pt-BR"));
    }
}

#[test]
fn provider_edits_and_locale_changes_preserve_headers_language_and_comments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let source = r#"[routing]
speech = { provider = 'voice', model = 'whisper-1' } # override
[providers.other]
kind = 'whisper'
model = 'whisper-1'
[providers.voice]
kind = 'whisper'
# recognition
transcription_language = 'en' # hint
[providers.voice.http_headers] # public
# project
X-Project = 'old' # project id
X-Remove = 'obsolete'
[providers.voice.cache]
cache_prompt = true # cache
[ui]
# display language
locale = 'es'
[screenshots]
dir = 'stills' # keep
"#;
    fs::write(&path, source).unwrap();
    let mut expected = AppConfig::from_file(&path).unwrap();
    let provider = expected.providers.get_mut("voice").unwrap();
    provider.transcription_language = Some("pt-BR".into());
    provider.http_headers = toml::from_str("x-project = 'new'\nX-App = 'desk'").unwrap();
    let saved = save_model_edit(
        &path,
        ModelEdit::Edit {
            original: "voice".into(),
            name: "voice".into(),
            provider: provider.clone(),
        },
    )
    .unwrap();
    assert_eq!(saved, expected);
    save_runtime_settings_patch(
        &path,
        &RuntimeSettingsPatch {
            locale: Some(deskdive::i18n::Locale::De),
            ..Default::default()
        },
    )
    .unwrap();
    expected.ui.locale = Some("de".into());
    assert_eq!(AppConfig::from_file(&path).unwrap(), expected);
    let text = fs::read_to_string(&path).unwrap();
    for line in source.lines().filter(|line| line.contains('#')) {
        let kept = line
            .replace("'old'", "\"new\"")
            .replace("'en'", "\"pt-BR\"");
        assert!(text.contains(&kept), "lost {line}");
    }
}

#[test]
fn inline_provider_metadata_edits_are_atomic_and_can_clear_both_options() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let source = r#"[providers.voice]
kind = 'whisper'
vision_max_edge = 1_568 # keep
http_headers = { X-App = 'desk' } # inline
transcription_language = 'fr'
"#;
    fs::write(&path, source).unwrap();
    let edit = |provider| {
        save_model_edit(
            &path,
            ModelEdit::Edit {
                original: "voice".into(),
                name: "voice".into(),
                provider,
            },
        )
    };
    let mut provider = AppConfig::from_file(&path).unwrap().providers["voice"].clone();
    provider.transcription_language = Some("bad/private".into());
    let err = edit(provider.clone()).unwrap_err();
    assert!(!format!("{err:?} {err}").contains("private"));
    assert_eq!(fs::read_to_string(&path).unwrap(), source);

    provider.transcription_language = Some("fr-CA".into());
    edit(provider.clone()).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        source.replace("'fr'", "\"fr-CA\"")
    );
    provider.transcription_language = None;
    provider.http_headers = Default::default();
    edit(provider.clone()).unwrap();
    assert_eq!(
        AppConfig::from_file(&path).unwrap().providers["voice"],
        provider
    );
}

#[test]
fn public_http_headers_reject_collisions_secrets_and_reserved_wire_fields() {
    use deskdive::config::PublicHttpHeaders;
    use serde_json::{from_value, json};
    for name in [
        "",
        "not a header",
        ":authority",
        "Authorization",
        "X-Api-Key",
        "X_API_KEY",
        "X-Access-Key",
        "X-Custom-Key",
        "X-Goog-Api-Key",
        "Cookie",
        "Set-Cookie",
        "X-Session-Token",
        "Host",
        "Forwarded",
        "X-Forwarded-Host",
        "Content-Length",
        "Transfer-Encoding",
        "TE",
        "Trailer",
        "Connection",
        "Keep-Alive",
        "Proxy-Authorization",
        "Proxy-Connection",
        "Upgrade",
        "Sec-WebSocket-Key",
    ] {
        let err = from_value::<PublicHttpHeaders>(json!({(name):"private-value"})).unwrap_err();
        assert!(!err.to_string().contains("private-value"));
    }
    let hex = ["01234567", "89abcdef", "01234567", "89abcdef"].concat();
    assert!(
        from_value::<PublicHttpHeaders>(json!({
            "Ocp-Apim-Subscription-Key": hex
        }))
        .is_err()
    );
    assert!(from_value::<PublicHttpHeaders>(json!({"X-App":"1","x-app":"2"})).is_err());
    assert!(serde_json::from_str::<PublicHttpHeaders>(r#"{"X-App":"1","X-App":"2"}"#).is_err());
    for value in [
        "a\nb",
        "a\rb",
        "a\tb",
        "a\0b",
        "a\x7fb",
        "Bearer hidden",
        "Basic YTpi",
        "sk-proj-test",
    ] {
        assert!(from_value::<PublicHttpHeaders>(json!({"x-app": value})).is_err());
    }
}

#[tokio::test]
async fn direct_websocket_handshake_carries_auth_but_no_public_http_metadata() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{Request, Response},
        },
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = ProviderConfig {
        kind: "gemini".into(),
        endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
        api_key_env: Some("CARGO_PKG_NAME".into()),
        http_headers: toml::from_str("x-project = 'http-only'").unwrap(),
        ..Default::default()
    };
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_hdr_async(stream, |req: &Request, res: Response| {
            assert_eq!(req.headers()["x-goog-api-key"], "deskdive");
            assert!(!req.headers().contains_key("x-project"));
            Ok(res)
        })
        .await
        .unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_text());
        socket
            .send(Message::text(r#"{"setupComplete":{}}"#))
            .await
            .unwrap();
    };
    let store = EnvFileStore::new("unused");
    let connect = deskdive::models::routing::authenticate_realtime(&provider, &store);
    tokio::time::timeout(Duration::from_secs(5), async {
        let (authenticated, ()) = tokio::join!(connect, server);
        assert!(authenticated);
    })
    .await
    .unwrap();
}

#[test]
fn malformed_toml_returns_config_error() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("deskdive.toml");
    let keys = ["a"; 81].join(".");
    fs::write(&file, format!("x = {{ {keys}, b }}\n[c]\n")).unwrap();

    assert!(matches!(
        AppConfig::from_file(&file),
        Err(ModelError::Config(message)) if message == "Invalid configuration TOML near line 1"
    ));
}

#[test]
fn config_parse_errors_report_only_category_and_one_based_line() {
    for (source, expected) in [
        (
            "# 私密\r\n[ui]\r\nlocale = 'sk-private' !",
            "Invalid configuration TOML near line 3",
        ),
        (
            "[providers.voice]\nkind = 'whisper'\n# private\ntimeout_secs = 'sk-private'",
            "Invalid configuration fields near line 4",
        ),
        (
            "[ui]\nhud_style = 'tray_only'",
            "Invalid configuration fields near line 2",
        ),
        (
            "[ui]\nhud_anchor = 'bottom_right'",
            "Invalid configuration fields near line 2",
        ),
    ] {
        let ModelError::Config(message) = AppConfig::from_toml_str(source).unwrap_err() else {
            panic!("expected a configuration error")
        };
        assert_eq!(message, expected);
    }
}

#[test]
fn reject_bad_references_and_never_serialize_literals() {
    for input in [
        "version=2\n[routing]",
        "[routing]\nbrain='absent'",
        "[routing]\n[control]\nmodel_timeout_secs=0",
        "[routing]\n[providers.a]\nkind='openai'\napi_key='literal'",
    ] {
        assert!(AppConfig::from_toml_str(input).is_err());
    }
    for raw in [
        "sk-proj-secret",
        "Bearer literal",
        "ghp_secret",
        "sk_live_example",
    ] {
        let mut app = AppConfig::from_file("deskdive.example.toml").unwrap();
        app.providers.get_mut("shared").unwrap().credential_name = Some(raw.into());
        assert!(toml::to_string(&app).is_err());
        let err = app.validate().unwrap_err();
        assert!(!err.to_string().contains(raw));
        assert!(preview_legacy_toml(&LEGACY.replace("CARGO_PKG_NAME", raw)).is_err());
    }
}

#[test]
fn credentials_use_native_file_access() {
    let source = include_str!("../src/config/credentials.rs").to_ascii_lowercase();
    assert!(!source.contains("powershell"));
}

#[cfg(unix)]
#[test]
fn credentials_reject_links_and_public_files_without_replacing_them() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("config");
    let store = EnvFileStore::new(dir.join("env"));
    let secret = SecretValue::new("original");
    store.store("account", &secret).unwrap();
    assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
    assert_eq!(store.path.metadata().unwrap().mode() & 0o777, 0o600);
    let original = fs::read(&store.path).unwrap();
    let reject = |store: &EnvFileStore| {
        assert!(store.lookup("account").is_err());
        assert!(store.names().is_err());
        assert!(store.store("account", &SecretValue::new("other")).is_err());
        assert!(store.remove("account").is_err());
    };

    let alias = root.path().join("alias");
    symlink(&dir, &alias).unwrap();
    reject(&EnvFileStore::new(alias.join("env")));
    let link = dir.join("link");
    let missing = dir.join("missing");
    for target in [&store.path, &missing] {
        symlink(target, &link).unwrap();
        reject(&EnvFileStore::new(&link));
        assert_eq!(fs::read_link(&link).unwrap(), *target);
        fs::remove_file(&link).unwrap();
    }
    assert!(!missing.exists());
    fs::hard_link(&store.path, &link).unwrap();
    reject(&store);
    fs::remove_file(link).unwrap();
    fs::set_permissions(&store.path, fs::Permissions::from_mode(0o644)).unwrap();
    reject(&store);
    assert_eq!(fs::read(&store.path).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn credentials_reject_a_symlinked_lock_before_writing() {
    let root = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(root.path().join("env"));
    let target = root.path().join("other");
    std::os::unix::fs::symlink(&target, root.path().join("env.lock")).unwrap();
    assert!(store.store("account", &SecretValue::new("secret")).is_err());
    assert!(!target.exists());
    assert!(!store.path.exists());
}

#[test]
fn credentials_precedence_redaction_and_atomic_concurrent_updates() {
    let temp = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(temp.path().join("config/env"));
    let secret = SecretValue::new("secret=123");
    assert_eq!(format!("{secret:?} {secret}"), "[REDACTED] [REDACTED]");
    store.store("account-one", &secret).unwrap();
    let mut p = ProviderConfig {
        kind: "openai-compat".into(),
        api_key_env: Some("CARGO_PKG_NAME".into()),
        credential_name: Some("account-one".into()),
        ..Default::default()
    };
    let before = fs::read(&store.path).unwrap();
    let (key, source) = store.resolve(&p).unwrap();
    assert_eq!(key.unwrap().expose(), "deskdive");
    assert_eq!(source, SecretSource::EnvVar);
    assert_eq!(before, fs::read(&store.path).unwrap());
    std::thread::scope(|scope| {
        for name in ["account-two", "account-three", "account-four"] {
            let store = &store;
            scope.spawn(move || store.store(name, &SecretValue::new(name)).unwrap());
        }
    });
    p.api_key_env = Some("DESKDIVE_V04_UNSET_TEST_KEY".into());
    assert_eq!(store.resolve(&p).unwrap().0.unwrap().expose(), "secret=123");
    store.remove("account-one").unwrap();
    assert!(store.resolve(&p).is_err());
    for name in ["account-two", "account-three", "account-four"] {
        p.credential_name = Some(name.into());
        assert_eq!(store.resolve(&p).unwrap().0.unwrap().expose(), name);
    }
    assert!(
        store
            .store("bad", &SecretValue::new("x\nINJECT=y"))
            .is_err()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&store.path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.resolve(&p).is_err());
    }
}

#[test]
fn doctor_does_not_require_vlx_workers_for_local_systemone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    for kind in ["systemone", "vlx", "os_then_vlx"] {
        fs::write(&path, format!(
            "version=1\n[routing]\nverify='check'\n[providers.check]\nkind='{kind}'\nendpoint='http://127.0.0.1:1/v1/systemone'"
        )).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_deskdive"))
            .args(["doctor", "--json", "--config"])
            .arg(&path)
            .env("HOME", dir.path())
            .env("DESKDIVE_DOCTOR_ALL_ROUTES", "0")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap();
        assert!(output.status.success());
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(report.contains("127.0.0.1:1"));
        for check in ["engine/vlx", "nvidia-smi"] {
            assert_eq!(report.contains(check), kind != "systemone", "{report}");
        }
    }
}

#[test]
fn doctor_filters_unused_workers_and_providers_unless_requested() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("config.toml");
    fs::write(
        &file,
        r#"[routing]
speech="disabled"
brain="disabled"
motor="direct"
verify="os"
[profiles.unused]
adapter="openai-compat"
endpoint="http://127.0.0.1:1/private"
api_key_env="UNUSED_TEST_KEY"
"#,
    )
    .unwrap();
    for all in [false, true] {
        let output = Command::new(env!("CARGO_BIN_EXE_deskdive"))
            .args(["doctor", "--json", "--config"])
            .arg(&file)
            .env("HOME", temp.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_DOCTOR_ALL_ROUTES")
            .args(all.then_some("--all-routes"))
            .output()
            .unwrap();
        assert!(output.status.success());
        let report = String::from_utf8(output.stdout).unwrap();
        for name in ["nvidia-smi", "engine/dexter", "engine/vlx"] {
            assert!(!report.contains(name), "{report}");
        }
        for name in ["UNUSED_TEST_KEY", "127.0.0.1:1"] {
            assert_eq!(report.contains(name), all, "{report}");
        }
        assert!(!report.contains("private"));
    }
}

#[tokio::test]
async fn probes_attempt_once_and_do_not_echo_server_data() {
    use doctor::ProbeFailure::*;
    for (scheme, expected) in [
        ("http", Status(503)),
        ("ws", WebSocketStatus(503)),
        ("https", Tls),
        ("wss", Tls),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "{scheme}://{}/service",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let size = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..size]).to_ascii_lowercase();
            assert!(!request.contains("authorization:"));
            socket.write_all(b"HTTP/1.1 503 private-sentinel\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        };
        let (result, ()) = tokio::join!(doctor::probe(&url), serve);
        assert_eq!(result.unwrap_err(), expected, "{scheme}");
        assert!(
            tokio::time::timeout(Duration::from_millis(40), listener.accept())
                .await
                .is_err()
        );
        drop(listener);
        assert_eq!(doctor::probe(&url).await, Err(Tcp));
    }
}

#[tokio::test]
async fn doctor_checks_each_distinct_resolved_model_for_a_shared_provider() {
    use deskdive::models::ModelError;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Store(Mutex<Vec<String>>);
    impl CredentialsStore for Store {
        fn resolve(
            &self,
            provider: &ProviderConfig,
        ) -> Result<(Option<SecretValue>, SecretSource), ModelError> {
            self.0.lock().unwrap().push(provider.model.clone().unwrap());
            Ok((None, SecretSource::Keyless))
        }
        fn store(&self, _: &str, _: &SecretValue) -> Result<(), ModelError> {
            unreachable!()
        }
        fn remove(&self, _: &str) -> Result<(), ModelError> {
            unreachable!()
        }
    }
    let config = AppConfig::from_toml_str(
        r#"
        [routing]
        brain = "shared"
        decide = {provider="shared", model="risk"}
        verify = {provider="shared", model="base"}
        [providers.shared]
        kind = "openai-compat"
        endpoint = "http://127.0.0.1:1"
        model = "base"
    "#,
    )
    .unwrap();
    let store = Store::default();
    doctor::models(&mut Default::default(), &config, &store, false)
        .await
        .unwrap();
    let mut checked = store.0.into_inner().unwrap();
    checked.sort();
    assert_eq!(checked, ["base", "risk"]);
}

#[tokio::test]
async fn doctor_accepts_successful_http_and_websocket_handshakes() {
    for scheme in ["http", "ws"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("{scheme}://{}/ws", listener.local_addr().unwrap())).unwrap();
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            if scheme == "ws" {
                tokio_tungstenite::accept_async(socket).await.unwrap();
            } else {
                let mut buf = [0; 1024];
                assert!(socket.read(&mut buf).await.unwrap() > 0);
                socket
                    .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                    .await
                    .unwrap();
            }
        };
        let (result, ()) = tokio::join!(doctor::probe(&url), serve);
        result.unwrap();
    }
    let url = Url::parse("http://user:secret@localhost:80/private?token=sentinel").unwrap();
    assert_eq!(
        doctor::probe(&url).await,
        Err(doctor::ProbeFailure::Endpoint)
    );
    // A DNS label longer than 63 bytes cannot be resolved.
    let url = Url::parse(&format!("http://{}.invalid/", "a".repeat(64))).unwrap();
    assert_eq!(doctor::probe(&url).await, Err(doctor::ProbeFailure::Dns));
}

#[test]
fn legacy_named_builtins_and_inline_roi_migrate_without_a_network_endpoint() {
    let source = r#"verify_roi = { x = 1, y = 2, width = 3, height = 4 } # region
[routing]
speech = "disabled"
brain = "disabled"
motor = "direct"
verify = "local_os"
[profiles.local_os]
adapter = "os"
"#;
    let preview = preview_legacy_toml(source).unwrap();
    assert!(preview.toml.contains("# region"));
    let app = AppConfig::from_toml_str(&preview.toml).unwrap();
    let runtime = to_routing_config(&app, None).unwrap();
    assert_eq!(runtime.profiles["local_os"].adapter, "os");
    assert_eq!(runtime.verify_roi.unwrap().width, 3);
}

#[test]
fn env_lookup_permissions_is_v1_decide_and_gemini_probe_url() {
    let temp = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(temp.path().join("env"));
    store
        .store("alpha", &SecretValue::new("v04-secret"))
        .unwrap();
    assert_eq!(
        store.lookup("alpha").unwrap().unwrap().expose(),
        "v04-secret"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&store.path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.lookup("alpha").is_err());
    }

    let routed = RoutingConfig::from_toml_str("[routing]\ndecide = 'local'\n").unwrap();
    assert_eq!(routed.routing.brain, "disabled");

    let gemini = ProfileConfig {
        adapter: "gemini-live".into(),
        model: None,
        endpoint: Some("wss://generativelanguage.googleapis.com".into()),
        api_key_env: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
        timeout_secs: None,
        vision_max_edge: None,
        ..Default::default()
    };
    assert!(gemini.probe_url().unwrap().path().ends_with(
        "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
    ));
    let wrong_scheme = ProfileConfig {
        endpoint: Some("https://generativelanguage.googleapis.com".into()),
        ..gemini
    };
    assert!(wrong_scheme.probe_url().is_err());
}

#[tokio::test]
async fn public_probes_recognize_post_only_routes_and_healthz_without_inference() {
    for health in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/v1/decider",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let serve = async {
            let mut paths = vec!["/v1/decider"];
            if health {
                paths.extend(["/v1/models", "/healthz"]);
            }
            for path in paths {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 2048];
                let n = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                assert!(request.starts_with(&format!("GET {path} ")), "{request}");
                assert!(!request.to_ascii_lowercase().contains("authorization:"));
                let status = match (health, path) {
                    (true, "/healthz") => "200 OK",
                    (true, _) => "404 Not Found",
                    (false, _) => "405 Method Not Allowed\r\nAllow: POST",
                };
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(doctor::probe(&url), serve)
        })
        .await
        .unwrap();
        result.unwrap();
    }
}

#[tokio::test]
async fn public_probes_fall_back_to_sibling_models_without_inference() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!(
        "http://{}/inference/go/openai/v1/chat/completions",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let serve = async {
        for (path, status) in [
            ("/inference/go/openai/v1/chat/completions", "404 Not Found"),
            ("/inference/go/openai/v1/models", "200 OK"),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 2048];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            assert!(request.starts_with(&format!("GET {path} ")), "{request}");
            assert!(!request.to_ascii_lowercase().contains("authorization:"));
            socket
                .write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(doctor::probe(&url), serve)
    })
    .await
    .unwrap();
    result.unwrap();
}

#[test]
fn generic_protocols_require_explicit_model_while_legacy_v03_migrates() {
    for kind in [
        "openai",
        "openai-compat",
        "openai-compatible",
        "openai-responses",
        "anthropic",
        "gemini-http",
        "ollama",
        "openai-transcribe",
        "cerebras",
    ] {
        let role = if kind == "openai-transcribe" {
            "speech"
        } else {
            "brain"
        };
        let err = AppConfig::from_toml_str(&format!(
            "version = 1\n[routing]\n{role} = 'p'\n[providers.p]\nkind = '{kind}'\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("missing a required 'model' field"),
            "{kind}: {err}"
        );
    }

    // Explicit model on a legacy v0.3 profile continues migrating cleanly.
    let migrated = preview_legacy_toml(
        "[routing]\nspeech='disabled'\nbrain='local'\nmotor='direct'\nverify='os'\n[profiles.local]\nadapter='ollama'\nmodel='qwen3:8b'\n",
    )
    .unwrap();
    let app = AppConfig::from_toml_str(&migrated.toml).unwrap();
    assert_eq!(app.providers["local"].model.as_deref(), Some("qwen3:8b"));
}
