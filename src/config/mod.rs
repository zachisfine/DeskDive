//! Versioned provider settings. Runtime v0.3 routing remains in `models`.

use crate::{
    control::{ActionPacing, ControlConfig, ControlValidation, ExecutionMode, UnknownTextFocus},
    desktop::Rect,
    models::{ModelError, ProfileConfig, RoutingConfig},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub mod credentials;
mod extensions;
pub mod legacy;
pub mod memory;
pub mod migrate;
pub mod persist;
pub mod policy;

pub use credentials::{CredentialsStore, EnvFileStore, SecretSource, SecretValue};
pub use extensions::*;
pub use memory::{
    EpochSnapshot, MemoryConfig, MemoryProfileId, MemoryRevision, MemorySnapshot, MemoryStore,
};
pub use policy::{ExternalPolicy, PolicySettings};

pub fn default_config_dir() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".config").join("deskdive"))
}

// These names are single directory entries on every supported platform.
macro_rules! local_id {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self("default".into())
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if !(1..=48).contains(&value.len())
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    || $crate::config::looks_secret(&value)
                {
                    return Err(concat!("Invalid ", stringify!($name)));
                }
                Ok(Self(value))
            }
        }

        impl std::str::FromStr for $name {
            type Err = &'static str;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_from(value.to_owned())
            }
        }
    };
}
use local_id;

local_id!(SkinId);

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub version: Option<u32>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub routing: RoleRoutes,
    #[serde(default)]
    pub control: ControlSettings,
    #[serde(default)]
    pub ui: UiSettings,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub recording: RecordingSettings,
    #[serde(default)]
    pub screenshots: ScreenshotSettings,
    #[serde(default)]
    pub watch: WatchConfig,
    #[serde(default)]
    pub uplinks: BTreeMap<String, UplinkConfig>,
    #[serde(default)]
    pub privacy: PrivacySettings,
    #[serde(default)]
    pub policy: PolicySettings,
    #[serde(default)]
    pub session_events: SessionEventSettings,
    #[serde(default)]
    pub logging: crate::logging::LoggingSettings,
    #[serde(default)]
    pub companion: CompanionSettings,
    #[serde(default)]
    pub surface: SurfaceSettings,
    #[serde(default)]
    pub frame_tap: FrameTapSettings,
    #[serde(default)]
    pub voice_output: VoiceOutputSettings,
}

impl std::fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppConfig")
            .field("version", &self.version)
            .field("providers", &self.providers.len())
            .field("uplinks", &self.uplinks.len())
            .finish_non_exhaustive()
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: Some(1),
            providers: BTreeMap::new(),
            routing: RoleRoutes::default(),
            control: ControlSettings::default(),
            ui: UiSettings::default(),
            memory: MemoryConfig::default(),
            recording: RecordingSettings::default(),
            screenshots: ScreenshotSettings::default(),
            watch: WatchConfig::default(),
            uplinks: BTreeMap::new(),
            privacy: PrivacySettings::default(),
            policy: PolicySettings::default(),
            session_events: SessionEventSettings::default(),
            logging: Default::default(),
            companion: CompanionSettings::default(),
            surface: SurfaceSettings::default(),
            frame_tap: FrameTapSettings::default(),
            voice_output: VoiceOutputSettings::default(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotSettings {
    pub dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QwenRegion {
    #[default]
    Beijing,
    Singapore,
}

/// Public, route-local HTTP metadata. Authentication has a separate source.
#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct PublicHttpHeaders(BTreeMap<String, String>);

impl std::fmt::Debug for PublicHttpHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PublicHttpHeaders([REDACTED])")
    }
}

impl PublicHttpHeaders {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    fn insert(&mut self, name: &str, value: String) -> Result<(), &'static str> {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| "Invalid HTTP header name")?;
        let name = name.as_str();
        if reserved_http_header(name)
            || looks_secret(name)
            || looks_secret(&value)
            || value.contains(char::is_control)
            || value
                .split_ascii_whitespace()
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("basic"))
        {
            return Err("Invalid or reserved public HTTP header");
        }
        if self.0.insert(name.to_owned(), value).is_some() {
            return Err("Duplicate HTTP header name");
        }
        Ok(())
    }
}

fn reserved_http_header(name: &str) -> bool {
    // Some HTTP gateways map underscores to hyphens.
    let key = name.replace('_', "-");
    matches!(
        key.as_str(),
        "host"
            | "forwarded"
            | "via"
            | "origin"
            | "referer"
            | "expect"
            | "connection"
            | "keep-alive"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "content-length"
            | "content-type"
            | "content-encoding"
            | "upgrade"
            | "www-authenticate"
            | "cookie2"
            | "set-cookie2"
            | "x-http-method-override"
            | "x-real-ip"
    ) || key.starts_with("proxy-")
        || key.starts_with("sec-websocket-")
        || key.starts_with("x-forwarded-")
        || key.ends_with("-key")
        || key.split('-').any(|part| {
            matches!(
                part,
                "authorization"
                    | "authentication"
                    | "auth"
                    | "cookie"
                    | "apikey"
                    | "token"
                    | "secret"
                    | "password"
                    | "session"
            )
        })
}

impl TryFrom<BTreeMap<String, String>> for PublicHttpHeaders {
    type Error = &'static str;

    fn try_from(raw: BTreeMap<String, String>) -> Result<Self, Self::Error> {
        let mut headers = Self::default();
        for (name, value) in raw {
            headers.insert(&name, value)?;
        }
        Ok(headers)
    }
}

// Read entries before a map deserializer can silently overwrite duplicates.
impl<'de> Deserialize<'de> for PublicHttpHeaders {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Headers;
        impl<'de> serde::de::Visitor<'de> for Headers {
            type Value = PublicHttpHeaders;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("public HTTP headers")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut headers = PublicHttpHeaders::default();
                while let Some((name, value)) = map.next_entry::<String, String>()? {
                    headers
                        .insert(&name, value)
                        .map_err(serde::de::Error::custom)?;
                }
                Ok(headers)
            }
        }
        de.deserialize_map(Headers)
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub kind: String,
    #[serde(default, skip_serializing_if = "PublicHttpHeaders::is_empty")]
    pub http_headers: PublicHttpHeaders,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    pub region: Option<QwenRegion>,
    pub workspace_id: Option<String>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub credential_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_store_false: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_confirmed_playback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<crate::models::LifecycleCapabilities>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub vision_max_edge: Option<u32>,
    pub vision_detail: Option<String>,
    pub cache: Option<ProviderCacheConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("has_endpoint", &self.endpoint.is_some())
            .field("has_model", &self.model.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCacheConfig {
    pub prompt_cache_key: Option<String>,
    pub anthropic_breakpoint: Option<bool>,
    pub gemini_prefix: Option<bool>,
    pub cache_prompt: Option<bool>,
    pub id_slot: Option<i32>,
    pub keep_alive: Option<String>,
}

/// A shared provider can serve different models for different roles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum RoleRoute {
    Named(String),
    WithModel { provider: String, model: String },
}

impl From<&str> for RoleRoute {
    fn from(name: &str) -> Self {
        Self::Named(name.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoleRoutes {
    pub speech: RoleRoute,
    pub brain: RoleRoute,
    pub decide: RoleRoute,
    pub motor: RoleRoute,
    pub verify: RoleRoute,
}

impl Default for RoleRoutes {
    fn default() -> Self {
        Self {
            speech: "disabled".into(),
            brain: "disabled".into(),
            decide: "local".into(),
            motor: "direct".into(),
            verify: "os".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlSettings {
    #[serde(skip_serializing_if = "default_hold_limit")]
    pub max_hold_ms: u16,
    pub interrupt_on_external_input: bool,
    pub unknown_text_focus: UnknownTextFocus,
    pub conversational_pointing: bool,
    pub wayland_monitor: bool,
    pub wayland_restore_token: bool,
    pub wayland_input: bool,
    pub execution_mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub wake_enabled: bool,
    pub wake_words: Vec<String>,
    pub early_asr_ms: u64,
    pub min_silence_ms: u64,
    pub min_speech_ms: u64,
    pub max_session_micro_usd: Option<u64>,
    pub model_timeout_secs: Option<u64>,
    pub monitor_id: Option<String>,
    pub verify_roi: Option<Rect>,
    pub action_block_enabled: bool,
    pub x11_repeat_key_gap_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_eot: Option<SpeechEotConfig>,
}

pub const DEFAULT_MAX_HOLD_MS: u16 = 250;
pub const HARD_MAX_HOLD_MS: u16 = 1_000;

fn default_hold_limit(limit: &u16) -> bool {
    *limit == DEFAULT_MAX_HOLD_MS
}

impl Default for ControlSettings {
    fn default() -> Self {
        Self {
            max_hold_ms: DEFAULT_MAX_HOLD_MS,
            interrupt_on_external_input: false,
            unknown_text_focus: UnknownTextFocus::Block,
            conversational_pointing: false,
            wayland_monitor: false,
            wayland_restore_token: false,
            wayland_input: false,
            execution_mode: ExecutionMode::default(),
            pacing: ActionPacing::default(),
            wake_enabled: false,
            wake_words: Vec::new(),
            early_asr_ms: 250,
            min_silence_ms: 600,
            min_speech_ms: 100,
            max_session_micro_usd: None,
            model_timeout_secs: None,
            monitor_id: None,
            verify_roi: None,
            action_block_enabled: false,
            x11_repeat_key_gap_ms: None,
            speech_eot: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeechEotConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchConfig {
    pub enabled: bool,
    pub interval_ms: u64,
    pub allow_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_ms: 2_000,
            allow_remote: false,
            max_calls: None,
            condition: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HudAnchor {
    TopLeft,
    #[default]
    TopRight,
    MiddleLeft,
    MiddleRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HudStyle {
    Companion,
    #[default]
    Pill,
    TrayOnly,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hud_monitor: Option<String>,
    pub share_annotations: bool,
    pub locale: Option<String>,
    pub hud_scale: Option<f32>,
    pub skin: SkinId,
    pub motion_trail: bool,
    pub hud_anchor: HudAnchor,
    pub hud_style: HudStyle,
    pub onboarding_completed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecordingSettings {
    pub output_dir: Option<String>,
    pub include_hud: bool,
    pub max_disk_mb: Option<u64>,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            output_dir: None,
            include_hud: true,
            max_disk_mb: None,
        }
    }
}

impl RecordingSettings {
    pub fn resolved_dir(&self) -> Option<PathBuf> {
        self.output_dir
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| default_config_dir().map(|dir| dir.join("recordings")))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UplinkKind {
    Acp,
    LocalStream,
    CodexAppServer,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UplinkConfig {
    #[serde(default)]
    pub enabled: bool,
    pub kind: UplinkKind,
    pub executable: String,
    #[serde(default)]
    pub argv: Vec<String>,
}

impl std::fmt::Debug for UplinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UplinkConfig")
            .field("enabled", &self.enabled)
            .field("kind", &self.kind)
            .field("args", &self.argv.len())
            .finish_non_exhaustive()
    }
}

fn invalid(message: &str) -> ModelError {
    ModelError::Config(message.into())
}

fn speech_endpoint(endpoint: &str, error: &str) -> Result<url::Url, ModelError> {
    let url = url::Url::parse(endpoint).map_err(|_| invalid(error))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid(error));
    }
    Ok(url)
}

// Parser diagnostics can include the entire source line, including credentials.
fn parse_error(source: &str, category: &str, span: Option<std::ops::Range<usize>>) -> ModelError {
    let Some(span) = span else {
        return invalid(category);
    };
    let line = 1 + source
        .bytes()
        .take(span.start)
        .filter(|&b| b == b'\n')
        .count();
    ModelError::Config(format!("{category} near line {line}"))
}

pub(crate) const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "pk-",
    "rk-",
    "sk_live_",
    "sk_test_",
    "pk_live_",
    "pk_test_",
    "rk_live_",
    "rk_test_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "glpat-",
    "aiza",
    "eyj",
];

pub(crate) fn looks_secret(value: &str) -> bool {
    value
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '/' | '='
                        | '.'
                        | ':'
                        | '#'
                        | '?'
                        | '&'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '\''
                        | '"'
                        | ','
                        | ';'
                        | '`'
                )
        })
        .any(|part| {
            let lower = part.to_ascii_lowercase();
            lower == "bearer"
                || SECRET_PREFIXES
                    .iter()
                    .any(|prefix| lower.starts_with(prefix))
                || part.starts_with("hf_")
                || (part.starts_with("AKIA")
                    && part.len() >= 16
                    && part.bytes().all(|b| b.is_ascii_alphanumeric()))
        })
}

#[test]
fn credential_prefixes_preserve_environment_references() {
    for name in [
        "HF_TOKEN",
        "OPENAI_API_KEY",
        "AKIA_FOO",
        "AKIA_LONG_ENV_NAME",
    ] {
        assert!(reference(name, true).is_ok(), "{name}");
    }
    assert!(reference("my.work", false).is_ok());
    for label in [
        "invalid_request",
        "provider.invalid_request",
        "rate_limit_exceeded",
        "AKIAshort",
    ] {
        assert!(!looks_secret(label));
    }
    for prefix in SECRET_PREFIXES {
        assert!(
            looks_secret(&format!("code={}fixture", prefix.to_ascii_uppercase())),
            "{prefix}"
        );
    }
    assert!(looks_secret("hf_abcdefghijklmnopqrstuvwxyz123456"));
    assert!(looks_secret("AKIAIOSFODNN7EXAMPLE"));
    assert!(looks_secret("upstream.gho_fixture"));
    assert!(looks_secret("AKIAIOSFODNN7EXAMPLE.expired"));
}

fn reference(name: &str, env: bool) -> Result<(), ModelError> {
    if name.is_empty()
        || looks_secret(name)
        || (env && name.starts_with(|c: char| c.is_ascii_digit()))
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || (!env && matches!(b, b'.' | b'-')))
    {
        return Err(invalid(
            "Expected a credential reference, never a literal secret",
        ));
    }
    Ok(())
}

pub const PROVIDER_KINDS: [&str; 15] = [
    "openai-compat",
    "openai-responses",
    "anthropic",
    "deepseek-chat",
    "gemini-live",
    "gemini-http",
    "qwen-omni-realtime",
    "ollama",
    "sglang-omni",
    "systemone",
    "openai-decisions",
    "openai-transcribe",
    "openai-grounding",
    "vla-msgpack",
    "aggregate",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelEdit {
    Add {
        name: String,
        provider: ProviderConfig,
    },
    Edit {
        original: String,
        name: String,
        provider: ProviderConfig,
    },
    Remove {
        name: String,
    },
    Bind {
        role: String,
        route: RoleRoute,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    Ok,
    AuthRequired,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStage {
    Endpoint,
    Dns,
    Tcp,
    Tls,
    Http,
    Websocket,
    Timeout,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderProbeResult {
    pub status: ProbeStatus,
    pub latency_ms: Option<u64>,
    pub stage: ProbeStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

pub fn effective_model_id(provider: &ProviderConfig) -> Option<&str> {
    crate::models::Catalog::builtin().effective_model(provider)
}

impl ProviderConfig {
    pub fn supports_role(&self, role: &str) -> bool {
        crate::models::CapabilityRole::from_name(role)
            .is_some_and(|r| crate::models::Catalog::builtin().supports_role(self, r))
    }

    pub fn profile(&self) -> ProfileConfig {
        let adapter = if let Some(proto) = self.protocol.as_deref()
            && let Some(wire) = crate::models::WireProtocol::from_name(proto)
        {
            wire.profile_adapter()
        } else {
            match self.kind.as_str() {
                "openai" | "openai-compatible" | "llama.cpp" | "llama-cpp" | "llamacpp"
                | "vllm" | "vllm-omni" | "sglang" | "seppia" | "strata" => "openai-compat",
                "sglang-omni" => "sglang-omni",
                "deepseek" => "deepseek-chat",
                "gemini" => {
                    if self
                        .endpoint
                        .as_deref()
                        .and_then(|url| url::Url::parse(url).ok())
                        .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
                    {
                        "gemini-http"
                    } else {
                        "gemini-live"
                    }
                }
                "whisper" => "openai-transcribe",
                "dexter" => "vla-msgpack",
                "vlx" | "opencode" | "opencode-systemone" => "systemone",
                kind => kind,
            }
        };
        let engine = crate::models::EnginePresetId::from_kind(self.kind.trim());
        ProfileConfig {
            adapter: adapter.into(),
            model: self.model.clone(),
            cache: self.cache.clone(),
            endpoint: if self.endpoint.is_none() && engine.is_known_local_engine() {
                crate::models::Catalog::builtin()
                    .resolve_protocol(self)
                    .and_then(|protocol| {
                        crate::models::catalog::resolve_endpoint(self, engine, protocol)
                    })
                    .ok()
                    .map(|endpoint| endpoint.0)
            } else if adapter == "qwen-omni-realtime" {
                crate::models::brain::qwen_omni_realtime::endpoint(self)
            } else {
                self.endpoint.clone()
            },
            api_key_env: self.api_key_env.clone(),
            thinking: self.thinking,
            supports_store_false: self.supports_store_false,
            tools: self.tools,
            strict_confirmed_playback: self.strict_confirmed_playback,
            lifecycle: self.lifecycle,
            reasoning_effort: self.reasoning_effort.clone(),
            timeout_secs: self.timeout_secs,
            vision_max_edge: self.vision_max_edge,
        }
    }

    fn validate_references(&self) -> Result<(), ModelError> {
        if let Some(name) = &self.api_key_env {
            reference(name, true)?;
        }
        if let Some(name) = &self.credential_name {
            reference(name, false)?;
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ModelError> {
        let cache = self.cache.as_ref();
        if [
            Some(self.kind.as_str()),
            self.protocol.as_deref(),
            self.workspace_id.as_deref(),
            self.model.as_deref(),
            self.endpoint.as_deref(),
            self.reasoning_effort.as_deref(),
            self.vision_detail.as_deref(),
            self.transcription_language.as_deref(),
            cache.and_then(|c| c.prompt_cache_key.as_deref()),
            cache.and_then(|c| c.keep_alive.as_deref()),
        ]
        .into_iter()
        .flatten()
        .any(looks_secret)
        {
            return Err(invalid("Remove literal credentials from provider settings"));
        }
        self.validate_references()?;
        if let Some(tag) = &self.transcription_language {
            let mut parts = tag.split('-');
            let language = parts.next().unwrap_or_default();
            if !(2..=8).contains(&language.len())
                || !language.bytes().all(|b| b.is_ascii_alphabetic())
                || parts.any(|part| {
                    !(1..=8).contains(&part.len())
                        || !part.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            {
                return Err(invalid("Invalid transcription language tag"));
            }
        }
        if self.kind.trim().is_empty()
            || self.model.as_ref().is_some_and(|s| s.trim().is_empty())
            || self.vision_max_edge == Some(0)
            || self.timeout_secs == Some(0)
        {
            return Err(invalid(
                "Invalid provider kind, model, timeout or vision size",
            ));
        }
        if let Some(protocol) = self.protocol.as_deref()
            && (protocol.trim().is_empty()
                || crate::models::WireProtocol::from_name(protocol).is_none())
        {
            return Err(invalid("Unsupported wire protocol"));
        }
        if let Some(endpoint) = &self.endpoint {
            let url = url::Url::parse(endpoint).map_err(|_| invalid("Invalid endpoint"))?;
            if !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid(
                    "Expected HTTP(S) or WS(S) endpoint without credentials, query or fragment",
                ));
            }
        }
        Ok(())
    }
}

impl RoleRoutes {
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &RoleRoute)> {
        [
            ("speech", &self.speech),
            ("brain", &self.brain),
            ("decide", &self.decide),
            ("motor", &self.motor),
            ("verify", &self.verify),
        ]
        .into_iter()
    }
}

impl RoleRoute {
    pub fn provider(&self) -> &str {
        match self {
            Self::Named(name) | Self::WithModel { provider: name, .. } => name,
        }
    }
}

/// Runtime-only. The provider keeps its credential references, never the value.
#[derive(Debug)]
pub struct ResolvedRole {
    pub provider: ProviderConfig,
    pub credential: Option<SecretValue>,
    pub source: SecretSource,
    pub timeout: Duration,
}

/// Keep unversioned v0.3 profiles and v1-only sections on the same parser
/// regardless of whether the caller needs the full app or only the routes.
pub(crate) fn is_v1(doc: &toml_edit::DocumentMut) -> bool {
    !doc.contains_key("profiles")
        && !doc.contains_key("verify_roi")
        && ([
            "version",
            "providers",
            "control",
            "ui",
            "memory",
            "recording",
            "screenshots",
            "watch",
            "uplinks",
            "privacy",
            "policy",
            "session_events",
            "logging",
            "companion",
            "surface",
            "frame_tap",
            "voice_output",
        ]
        .iter()
        .any(|key| doc.contains_key(key))
            || doc
                .get("routing")
                .and_then(toml_edit::Item::as_table_like)
                .is_some_and(|routing| routing.contains_key("decide")))
}

impl AppConfig {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ModelError> {
        let source = fs::read_to_string(path)
            .map_err(|e| invalid(&format!("Cannot read configuration ({})", e.kind())))?;
        Self::from_toml_str(&source)
    }

    pub fn from_toml_str(source: &str) -> Result<Self, ModelError> {
        let doc = source
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| parse_error(source, "Invalid configuration TOML", e.span()))?;
        if !is_v1(&doc) {
            return legacy::normalize_v03(&RoutingConfig::from_toml_str(source)?);
        }
        let mut config: Self = toml::from_str(source)
            .map_err(|e| parse_error(source, "Invalid configuration fields", e.span()))?;
        config.version.get_or_insert(1);
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ModelError> {
        self.logging
            .validate()
            .map_err(|e| invalid(&e.to_string()))?;
        if self.version.is_some_and(|v| v != 1) {
            return Err(invalid("Unsupported configuration version"));
        }
        if !(1..=HARD_MAX_HOLD_MS).contains(&self.control.max_hold_ms) {
            return Err(invalid("control.max_hold_ms must be between 1 and 1000"));
        }
        if !(1..=crate::surface::frame::MAX_FPS).contains(&self.frame_tap.max_fps) {
            return Err(invalid("frame_tap.max_fps must be between 1 and 30"));
        }
        if self.surface.source == SurfaceSource::External && self.surface.external.is_none() {
            return Err(invalid(
                "External surface requires surface.external.program",
            ));
        }
        for (program, args) in self
            .policy
            .external
            .iter()
            .map(|p| (&p.program, &p.args))
            .chain(self.surface.external.iter().map(|s| (&s.program, &s.args)))
        {
            if program.trim().is_empty()
                || std::iter::once(program)
                    .chain(args)
                    .any(|s| s.contains(['\0', '\r', '\n']) || looks_secret(s))
            {
                return Err(invalid("Invalid helper program or arguments"));
            }
        }
        if self
            .privacy
            .excluded_apps
            .iter()
            .chain(&self.policy.allowed_apps)
            .chain(&self.policy.allowed_url_hosts)
            .chain(&self.ui.hud_monitor)
            .any(|s| s.trim().is_empty() || s.contains('\0') || looks_secret(s))
        {
            return Err(invalid(
                "Invalid application, URL host or HUD monitor identifier",
            ));
        }
        if let Some(endpoint) = &self.voice_output.endpoint {
            speech_endpoint(endpoint, "Invalid voice output endpoint")?;
        } else if self.voice_output.enabled {
            return Err(invalid("Voice output requires an endpoint"));
        }
        if self.voice_output.sample_rate == Some(0)
            || self
                .voice_output
                .model
                .iter()
                .chain(&self.voice_output.voice)
                .any(|s| s.trim().is_empty() || looks_secret(s))
        {
            return Err(invalid("Invalid voice output settings"));
        }
        if self
            .screenshots
            .dir
            .as_ref()
            .is_some_and(|dir| dir.to_string_lossy().trim().is_empty())
        {
            return Err(invalid("screenshots.dir must not be empty"));
        }
        ControlValidation::model_timeout_secs(self.control.model_timeout_secs)
            .map_err(|_| invalid("model_timeout_secs must be positive"))?;
        if self
            .control
            .verify_roi
            .is_some_and(|r| r.width == 0 || r.height == 0)
            || self.ui.hud_scale.is_some_and(|s| !s.is_finite() || s <= 0.)
        {
            return Err(invalid(
                "Verification dimensions and HUD scale must be positive",
            ));
        }
        if self.control.monitor_id.as_deref().is_some_and(looks_secret)
            || self.ui.locale.as_deref().is_some_and(looks_secret)
            || self
                .control
                .wake_words
                .iter()
                .any(|word| looks_secret(word))
        {
            return Err(invalid("Remove literal credentials from settings"));
        }
        if self.control.wake_enabled && self.control.wake_words.is_empty()
            || self
                .control
                .wake_words
                .iter()
                .any(|word| word.trim().is_empty())
            || self.control.early_asr_ms > self.control.min_silence_ms
            || self.control.min_speech_ms == 0
        {
            return Err(invalid("Invalid wake words or speech timing"));
        }
        if self.recording.max_disk_mb == Some(0)
            || self.recording.output_dir.as_deref().is_some_and(|dir| {
                dir.trim().is_empty() || dir.contains(['\0', '\r', '\n']) || looks_secret(dir)
            })
        {
            return Err(invalid("Invalid recording settings"));
        }
        if let Some(eot) = &self.control.speech_eot {
            if eot.timeout_ms == Some(0)
                || eot
                    .threshold
                    .is_some_and(|t| !t.is_finite() || !(0.0..=1.0).contains(&t))
            {
                return Err(invalid("Invalid speech EOT settings"));
            }
            if let Some(endpoint) = eot.endpoint.as_deref() {
                let url = speech_endpoint(endpoint, "Invalid speech EOT endpoint")?;
                // Match the controlled recognizer's loopback-only wake policy.
                let loopback = match url.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(url::Host::Domain("localhost")) => true,
                    _ => false,
                };
                if self.control.wake_enabled && !loopback {
                    return Err(invalid("Wake-enabled speech EOT endpoint must be loopback"));
                }
            } else if eot.enabled {
                return Err(invalid("Speech EOT requires an endpoint"));
            }
        }
        if self.watch.interval_ms == 0
            || self.watch.max_calls == Some(0)
            || self
                .watch
                .condition
                .as_deref()
                .is_some_and(|c| c.trim().is_empty() || c.contains('\0') || looks_secret(c))
        {
            return Err(invalid("Invalid watch settings"));
        }
        for (name, uplink) in &self.uplinks {
            if name.trim().is_empty()
                || uplink.executable.trim().is_empty()
                || [name, &uplink.executable]
                    .into_iter()
                    .chain(&uplink.argv)
                    .any(|s| s.contains(['\0', '\r', '\n']) || looks_secret(s))
            {
                return Err(invalid("Invalid uplink name, executable or arguments"));
            }
        }
        for (name, provider) in &self.providers {
            if name.trim().is_empty() || looks_secret(name) {
                return Err(invalid("Invalid provider name"));
            }
            provider.validate()?;
        }
        crate::models::RoutePlan::resolve(self, &crate::models::Catalog::builtin())?;
        Ok(())
    }

    pub fn active_provider(
        &self,
        role: &str,
        route: &RoleRoute,
    ) -> Result<Option<ProviderConfig>, ModelError> {
        let name = route.provider();
        if matches!(
            (role, name),
            (_, "disabled")
                | ("speech", "passthrough")
                | ("decide", "local")
                | ("motor", "direct")
                | ("verify", "os")
        ) {
            return match route {
                RoleRoute::Named(_) => Ok(None),
                _ => Err(invalid("Built-in routes do not accept model overrides")),
            };
        }
        let mut provider = self
            .providers
            .get(name)
            .ok_or_else(|| invalid("Route refers to an unknown provider"))?
            .clone();
        if let RoleRoute::WithModel { model, .. } = route {
            provider.model = Some(model.clone());
        }
        provider.validate()?;
        if provider.protocol.is_none()
            && matches!(
                (role, provider.kind.as_str()),
                (_, "disabled")
                    | ("speech", "passthrough")
                    | ("decide", "local")
                    | ("motor", "direct")
                    | ("verify", "os")
            )
        {
            return match route {
                RoleRoute::Named(_) => Ok(Some(provider)),
                _ => Err(invalid("Built-in routes do not accept model overrides")),
            };
        }
        let role_kind = crate::models::CapabilityRole::from_name(role)
            .ok_or_else(|| invalid("Unknown role"))?;
        let resolved =
            crate::models::Catalog::builtin().resolve_provider(name, &provider, role_kind)?;
        provider.endpoint = Some(resolved.endpoint.0);
        Ok(Some(provider))
    }

    pub fn resolve_role(
        &self,
        role: &str,
        store: &dyn CredentialsStore,
    ) -> Result<Option<ResolvedRole>, ModelError> {
        self.validate()?;
        let (_, route) = self
            .routing
            .iter()
            .find(|(key, _)| *key == role)
            .ok_or_else(|| invalid("Unknown role"))?;
        let Some(provider) = self.active_provider(role, route)? else {
            return Ok(None);
        };
        let (credential, source) = store.resolve(&provider)?;
        let timeout = provider
            .timeout_secs
            .or(self.control.model_timeout_secs)
            .map(Duration::from_secs)
            .unwrap_or_else(|| ControlConfig::default().model_timeout);
        Ok(Some(ResolvedRole {
            provider,
            credential,
            source,
            timeout,
        }))
    }
}

// Public fields can be edited after parsing. Check again at the persistence boundary.
impl Serialize for AppConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::{ser::Error, ser::SerializeStruct};
        self.validate().map_err(S::Error::custom)?;
        // Omit inactive extensions so legacy files retain their original v1 shape.
        macro_rules! fields {
            ($($required:ident),+ ; $($optional:ident),+) => {{
                $(let $optional = self.$optional != Default::default();)+
                let total = [$(stringify!($required)),+].len()
                    + [$($optional),+].into_iter().filter(|&present| present).count();
                let mut state = serializer.serialize_struct("AppConfig", total)?;
                $(state.serialize_field(stringify!($required), &self.$required)?;)+
                $(if $optional {
                    state.serialize_field(stringify!($optional), &self.$optional)?;
                })+
                state.end()
            }};
        }
        fields!(
            version, providers, routing, control, ui, memory, recording, screenshots, watch, uplinks;
            privacy, policy, session_events, logging, companion, surface, frame_tap, voice_output
        )
    }
}
