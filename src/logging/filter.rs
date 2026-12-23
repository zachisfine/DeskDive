//! Resolve the operator vocabulary once. Only metadata reaches this filter.
use std::{ffi::OsStr, str::FromStr};

use serde::{Deserialize, Serialize};
use tracing::Level;

use super::InitError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Off,
    Error,
    #[default]
    Warn,
    Info,
    Debug,
    Trace,
}

impl FromStr for LogLevel {
    type Err = InitError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            _ => Err(InitError::InvalidLevel),
        }
    }
}

impl From<Level> for LogLevel {
    fn from(level: Level) -> Self {
        match level {
            Level::ERROR => Self::Error,
            Level::WARN => Self::Warn,
            Level::INFO => Self::Info,
            Level::DEBUG => Self::Debug,
            Level::TRACE => Self::Trace,
        }
    }
}

const DOMAINS: &[(&str, &[&str])] = &[
    (
        "app",
        &[
            "cli",
            "config",
            "diagnostics",
            "doctor",
            "bench",
            "connect",
            "logging",
        ],
    ),
    ("daemon", &["daemon", "host", "mcp", "subprocess"]),
    ("control", &["control", "fluidity"]),
    (
        "desktop",
        &["desktop", "surface", "frame", "session", "headless"],
    ),
    ("models", &["models"]),
    ("media", &["audio", "recording", "screenshots"]),
    (
        "ui",
        &["interactive", "overlay", "tray", "tui", "i18n", "ui_copy"],
    ),
    (
        "data",
        &["context", "session_events", "telemetry", "decimal"],
    ),
];

const ENV_WARNING: &str = "Invalid RUST_LOG ignored. Using the configured logging level.";

pub(super) struct Filter {
    default: LogLevel,
    targets: Vec<(String, LogLevel)>,
}

impl Filter {
    pub(super) fn settings(spec: &str) -> Result<Self, InitError> {
        Self::parse(spec, false)
    }

    pub(super) fn resolve(
        configured: &str,
        cli: Option<&str>,
        env: Option<&OsStr>,
    ) -> Result<(Self, Option<&'static str>), InitError> {
        // A bad explicit flag is a usage error even when an environment override exists.
        let fallback = Self::settings(cli.unwrap_or(configured))?;
        let Some(env) = env else {
            return Ok((fallback, None));
        };
        match env.to_str().and_then(|s| Self::parse(s, true).ok()) {
            Some(filter) => Ok((filter, None)),
            None => Ok((fallback, Some(ENV_WARNING))),
        }
    }

    fn parse(spec: &str, raw: bool) -> Result<Self, InitError> {
        let mut default = None;
        let mut targets = Vec::new();
        for directive in spec.split(',').map(str::trim) {
            let Some((key, level)) = directive.split_once('=') else {
                if default.is_some() {
                    return Err(InitError::InvalidLevel);
                }
                default = Some(directive.parse()?);
                continue;
            };
            let key = key.trim();
            let level = level.trim().parse()?;
            if let Some((_, modules)) = DOMAINS.iter().find(|(alias, _)| *alias == key) {
                for module in *modules {
                    targets.push((format!("deskdive::{module}"), level));
                }
            } else if raw
                && key.split("::").all(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                })
            {
                targets.push((key.to_owned(), level));
            } else {
                return Err(InitError::UnknownDomain);
            }
        }
        Ok(Self {
            default: default.unwrap_or_default(),
            targets,
        })
    }

    pub(super) fn enabled(&self, target: &str, level: Level) -> bool {
        if !matches_target(target, "deskdive") {
            return false;
        }
        // Most specific wins. max_by_key selects the last directive on ties.
        let threshold = self
            .targets
            .iter()
            .filter(|(prefix, _)| matches_target(target, prefix))
            .max_by_key(|(prefix, _)| prefix.len())
            .map_or(self.default, |(_, level)| *level);
        LogLevel::from(level) <= threshold
    }
}

fn matches_target(target: &str, prefix: &str) -> bool {
    target
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains_expand_on_module_boundaries_with_warn_fallback() {
        assert_eq!(DOMAINS.len(), 8);
        for (alias, modules) in DOMAINS {
            let filter = Filter::settings(&format!("{alias}=debug")).unwrap();
            for module in *modules {
                let target = format!("deskdive::{module}");
                assert!(filter.enabled(&target, Level::DEBUG));
                assert!(filter.enabled(&format!("{target}::inner"), Level::INFO));
                assert!(!filter.enabled(&format!("{target}_extra"), Level::INFO));
                assert!(!filter.enabled(&target, Level::TRACE));
            }
            assert!(filter.enabled("deskdive", Level::WARN));
            assert!(!filter.enabled("deskdive", Level::INFO));
        }
        let filter = Filter::settings("off,desktop=trace,control=debug").unwrap();
        assert!(filter.enabled("deskdive::fluidity", Level::DEBUG));
        assert!(!filter.enabled("deskdive::session_events", Level::ERROR));
    }

    #[test]
    fn environment_targets_are_specific_and_dependencies_are_never_enabled() {
        let (filter, warning) = Filter::resolve(
            "off",
            Some("error"),
            Some(OsStr::new(
                "trace,deskdive::daemon::uplink=debug,daemon=off,hyper=trace",
            )),
        )
        .unwrap();
        assert_eq!(warning, None);
        assert!(filter.enabled("deskdive::daemon::uplink::child", Level::DEBUG));
        assert!(!filter.enabled("deskdive::daemon::uplink", Level::TRACE));
        assert!(!filter.enabled("deskdive::daemon", Level::ERROR));
        assert!(filter.enabled("deskdive", Level::TRACE));
        for foreign in [
            "hyper",
            "deskdive_extra",
            "deskdiveX::cli",
            "deskdive:",
            "tokio::net",
        ] {
            assert!(!filter.enabled(foreign, Level::ERROR));
        }
    }

    #[test]
    fn invalid_specs_are_sanitized_and_precedence_is_per_source() {
        for spec in [
            "",
            "warn,info",
            "app=",
            "bad-private=info",
            "deskdive::cli=trace",
            ",debug",
        ] {
            let err = Filter::settings(spec).err().unwrap();
            assert!(!err.to_string().contains("private"));
        }
        let (configured, notice) = Filter::resolve("info", None, None).unwrap();
        assert!(configured.enabled("deskdive", Level::INFO));
        assert_eq!(notice, None);
        for invalid in [
            "",
            "warn,cli=private",
            "app::=debug",
            "trace,,warn",
            "bad private",
        ] {
            let (cli, warning) =
                Filter::resolve("info", Some("off"), Some(OsStr::new(invalid))).unwrap();
            assert!(!cli.enabled("deskdive", Level::ERROR));
            assert_eq!(warning, Some(ENV_WARNING));
            assert!(!warning.unwrap().contains("private"));
        }
    }
}
