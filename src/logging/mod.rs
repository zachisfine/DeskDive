//! Best-effort operational diagnostics. Independent of session events and content tracing.
mod filter;
mod record;
mod redact;
mod writer;

use std::{
    fmt, io,
    path::{Path, PathBuf},
    str::FromStr,
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
use tracing::{Event, Metadata, span};
use tracing_subscriber::{
    Layer, Registry,
    layer::{Context, SubscriberExt},
};

use filter::Filter;
pub use filter::LogLevel;
use record::{Fields, Record};
pub use writer::tail;

static NEXT_REQ: AtomicU64 = AtomicU64::new(1);

/// Process-local correlation, independent of caller-supplied request IDs.
pub(crate) fn next_req() -> u64 {
    NEXT_REQ.fetch_add(1, Ordering::Relaxed)
}

/// Mint once when starting a session, independent of its protocol UUID.
#[allow(dead_code)] // Session wiring is separate from subscriber installation.
pub(crate) fn session_tag() -> String {
    record::session_tag()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Text,
    Jsonl,
}

impl FromStr for LogFormat {
    type Err = InitError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "text" => Ok(Self::Text),
            "jsonl" => Ok(Self::Jsonl),
            _ => Err(InitError::InvalidFormat),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessRole {
    Foreground,
    Daemon,
    Mcp,
    Ui,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingSettings {
    pub level: String,
    pub format: LogFormat,
    pub max_file_bytes: u64,
    pub file: Option<String>,
}

impl Default for LoggingSettings {
    fn default() -> Self {
        Self {
            level: "warn".into(),
            format: LogFormat::Text,
            max_file_bytes: 2_097_152,
            file: None,
        }
    }
}

impl LoggingSettings {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn validate(&self) -> Result<(), InitError> {
        if !matches!(self.max_file_bytes, 0 | 4_096..=16_777_216) {
            return Err(InitError::InvalidSize);
        }
        if let Some(file) = &self.file
            && (file.trim().is_empty()
                || file.contains('\0')
                || Path::new(file).file_name().is_none())
        {
            return Err(InitError::InvalidFile);
        }
        Filter::settings(&self.level)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct LogOverrides {
    pub level: Option<String>,
    pub format: Option<LogFormat>,
    pub file: Option<PathBuf>,
    /// Directory containing the TOML file.
    pub base_dir: Option<PathBuf>,
    /// Private runtime directory used for bare filenames and daemon.log.
    pub run_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub enum InitError {
    InvalidLevel,
    UnknownDomain,
    InvalidFormat,
    InvalidSize,
    InvalidFile,
    AlreadyInstalled,
    Io(io::Error),
}

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidLevel => "Invalid logging level. Use off, error, warn, info, debug or trace.",
            Self::UnknownDomain => "Unknown logging domain. Use app, daemon, control, desktop, models, media, ui or data.",
            Self::InvalidFormat => "Invalid logging format. Use text or jsonl.",
            Self::InvalidSize => "logging.max_file_bytes must be 0 or between 4096 and 16777216.",
            Self::InvalidFile => "Invalid logging file path.",
            Self::AlreadyInstalled => "A global tracing subscriber is already installed.",
            Self::Io(_) => "Could not start the log writer.",
        })
    }
}

impl std::error::Error for InitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for InitError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Resolve without creating a file or directory. None selects stderr.
pub fn resolve_target_path(
    settings: &LoggingSettings,
    overrides: &LogOverrides,
    role: ProcessRole,
) -> io::Result<Option<PathBuf>> {
    if settings.max_file_bytes == 0 {
        return Ok(None);
    }
    let config_dir = || crate::config::default_config_dir().ok_or(io::ErrorKind::NotFound);
    let run_dir = || {
        overrides
            .run_dir
            .clone()
            .map_or_else(|| config_dir().map(|p| p.join("run")), Ok)
    };
    let Some(file) = overrides
        .file
        .as_deref()
        .or_else(|| settings.file.as_deref().map(Path::new))
    else {
        return if role == ProcessRole::Daemon {
            Ok(Some(run_dir()?.join("daemon.log")))
        } else {
            Ok(None)
        };
    };
    if file.file_name().is_none() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = if file.parent() == Some(Path::new("")) {
        run_dir()?.join(file)
    } else if overrides.file.is_none() && file.is_relative() {
        overrides
            .base_dir
            .clone()
            .map_or_else(config_dir, Ok)?
            .join(file)
    } else {
        file.to_owned()
    };
    Ok(Some(path))
}

pub type InitResult = Result<Guard, InitError>;

#[must_use = "keep the log writer alive until execution cleanup is complete"]
pub struct Guard {
    worker: writer::Worker,
    warning: Option<&'static str>,
}

impl Guard {
    /// A single sanitized startup notice for the caller to present, if needed.
    pub fn warning(&self) -> Option<&str> {
        self.warning
    }

    /// Close publication and allow up to 250 ms for the worker to drain.
    pub fn shutdown(self) {
        drop(self.worker);
    }
}

/// Install once per process, after early CLI dispatch and before starting services.
/// The process panic hook is replaced with a fixed event that excludes the payload.
pub fn install(
    settings: &LoggingSettings,
    overrides: &LogOverrides,
    role: ProcessRole,
) -> Result<Guard, InitError> {
    let (layer, guard) = prepare(
        settings,
        overrides,
        role,
        std::env::var_os("RUST_LOG").as_deref(),
    )?;
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))
        .map_err(|_| InitError::AlreadyInstalled)?;
    std::panic::set_hook(Box::new(|_| {
        tracing::error!(target: "deskdive::logging", parent: None, "process_panic");
    }));
    Ok(guard)
}

fn prepare(
    settings: &LoggingSettings,
    overrides: &LogOverrides,
    role: ProcessRole,
    env: Option<&std::ffi::OsStr>,
) -> Result<(Operational, Guard), InitError> {
    settings.validate()?;
    let (filter, warning) = Filter::resolve(&settings.level, overrides.level.as_deref(), env)?;
    let path = resolve_target_path(settings, overrides, role)?;
    let format = overrides.format.unwrap_or(settings.format);
    let (queue, worker) = writer::start(path.as_deref(), settings.max_file_bytes, format)?;
    Ok((Operational { filter, queue }, Guard { worker, warning }))
}

struct Operational {
    filter: Filter,
    queue: writer::Queue,
}

impl Layer<Registry> for Operational {
    fn enabled(&self, meta: &Metadata<'_>, _: Context<'_, Registry>) -> bool {
        self.filter.enabled(meta.target(), *meta.level())
    }

    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, Registry>) {
        if let Some(span) = ctx.span(id) {
            let mut fields = Fields::default();
            attrs.record(&mut fields);
            self.queue.omitted(fields.omitted);
            span.extensions_mut().insert(fields);
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, Registry>) {
        if let Some(span) = ctx.span(id) {
            // Format outside the extension lock. Rebuild to reclaim replaced strings.
            let mut updated = Fields::default();
            values.record(&mut updated);
            if let Some(previous) = span.extensions_mut().get_mut::<Fields>() {
                updated.inherit(previous);
                self.queue.omitted(updated.omitted);
                *previous = updated;
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, Registry>) {
        if self.queue.closed() {
            return;
        }
        let mut record = Record::capture(event);
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope {
                if let Some(fields) = span.extensions().get::<Fields>() {
                    record.fields.inherit(fields);
                }
            }
        }
        self.queue.publish(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, fs};

    #[test]
    fn strict_settings_defaults_and_validation() {
        let mut settings: LoggingSettings = toml::from_str("").unwrap();
        assert!(settings.is_default());
        assert_eq!(settings.level, "warn");
        assert_eq!(settings.format, LogFormat::Text);
        assert_eq!(settings.max_file_bytes, 2_097_152);
        assert_eq!(settings.file, None);
        assert!(toml::from_str::<LoggingSettings>("extra = true").is_err());
        assert!(toml::from_str::<LoggingSettings>("format = 'pretty'").is_err());
        settings = toml::from_str("level='control=trace'\nformat='jsonl'\nfile='a.log'").unwrap();
        assert!(!settings.is_default());
        assert_eq!(settings.format, LogFormat::Jsonl);
        for size in [0, 4096, 16_777_216] {
            settings.max_file_bytes = size;
            settings.validate().unwrap();
        }
        for size in [1, 4095, 16_777_217, u64::MAX] {
            settings.max_file_bytes = size;
            assert!(matches!(settings.validate(), Err(InitError::InvalidSize)));
        }
        settings.max_file_bytes = 4096;
        settings.level = "canary=trace".into();
        assert!(
            !settings
                .validate()
                .unwrap_err()
                .to_string()
                .contains("canary")
        );
    }

    #[test]
    fn file_overrides_follow_origin_and_role_without_side_effects() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let run = root.path().join("run");
        let base = root.path().join("config");
        let mut settings = LoggingSettings::default();
        let mut flags = LogOverrides {
            run_dir: Some(run.clone()),
            base_dir: Some(base.clone()),
            ..Default::default()
        };
        for role in [ProcessRole::Foreground, ProcessRole::Mcp, ProcessRole::Ui] {
            assert_eq!(resolve_target_path(&settings, &flags, role)?, None);
        }
        let role = ProcessRole::Daemon;
        assert_eq!(
            resolve_target_path(&settings, &flags, role)?,
            Some(run.join("daemon.log"))
        );
        settings.file = Some("configured.log".into());
        assert_eq!(
            resolve_target_path(&settings, &flags, role)?,
            Some(run.join("configured.log"))
        );
        settings.file = Some("other/configured.log".into());
        assert_eq!(
            resolve_target_path(&settings, &flags, role)?,
            Some(base.join("other/configured.log"))
        );
        flags.file = Some("cli.log".into());
        assert_eq!(
            resolve_target_path(&settings, &flags, role)?,
            Some(run.join("cli.log"))
        );
        for path in [PathBuf::from("./cli.log"), root.path().join("absolute.log")] {
            flags.file = Some(path.clone());
            assert_eq!(resolve_target_path(&settings, &flags, role)?, Some(path));
        }
        assert_eq!(root.path().read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn diskless_creates_no_runtime_directory_log_or_lock() {
        let root = tempfile::tempdir().unwrap();
        let settings = LoggingSettings {
            max_file_bytes: 0,
            file: Some("config.log".into()),
            ..Default::default()
        };
        let flags = LogOverrides {
            run_dir: Some(root.path().join("run")),
            ..Default::default()
        };
        for file in [None, Some(root.path().join("cli.log"))] {
            let flags = LogOverrides {
                file,
                ..flags.clone()
            };
            assert_eq!(
                resolve_target_path(&settings, &flags, ProcessRole::Daemon).unwrap(),
                None
            );
            let (_subscriber, guard) =
                prepare(&settings, &flags, ProcessRole::Daemon, None).unwrap();
            guard.shutdown();
        }
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn real_subscriber_respects_span_context_filters_and_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("operations.log");
        let flags = LogOverrides {
            level: Some("off".into()),
            format: Some(LogFormat::Jsonl),
            file: Some(path.clone()),
            ..Default::default()
        };
        let (layer, guard) = prepare(
            &LoggingSettings::default(),
            &flags,
            ProcessRole::Mcp,
            Some(OsStr::new("trace")),
        )
        .unwrap();
        assert!(guard.warning().is_none());
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "deskdive_other", "foreign");
            tracing::trace!(target: "hyper::http", "foreign");
            let span = tracing::info_span!(target: "deskdive::cli", "request", req=9, attempt=tracing::field::Empty);
            span.record("attempt", 4u64);
            let _entered = span.enter();
            tracing::trace!(target: "deskdive::models", req=10, token="canary", "finished");
            tracing::info!(target: "deskdive::host", "processed");
            guard.shutdown();
            tracing::warn!(target: "deskdive::cli", "after shutdown");
        });
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("canary"));
        let lines = tail(&path, 10).unwrap();
        assert_eq!(lines.len(), 2, "{text}");
        let event: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(event["level"], "TRACE");
        assert_eq!(event["fields"]["req"], 10);
        assert_eq!(event["fields"]["attempt"], 4);
        assert_eq!(event["fields"]["message"], "finished");
        let second: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(second["fields"]["req"], 9);
    }

    #[test]
    fn invalid_env_notice_and_cli_fallback_are_independent_of_sink() {
        let dir = tempfile::tempdir().unwrap();
        let flags = LogOverrides {
            run_dir: Some(dir.path().to_owned()),
            level: Some("off,control=debug".into()),
            ..Default::default()
        };
        let (layer, guard) = prepare(
            &LoggingSettings::default(),
            &flags,
            ProcessRole::Daemon,
            Some(OsStr::new("trace,control=canary")),
        )
        .unwrap();
        let warning = guard.warning().unwrap();
        assert!(warning.contains("RUST_LOG") && !warning.contains("canary"));
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::warn!(target: "deskdive::models", "off");
            tracing::debug!(target: "deskdive::fluidity", "motion");
        });
        guard.shutdown();
        let lines = tail(&dir.path().join("daemon.log"), 10).unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("motion"));
    }

    #[test]
    fn process_install_keeps_stdout_clean_and_excludes_panic_payloads() {
        // Isolate both process globals from the rest of the test harness.
        const CHILD: &str = "DESKDIVE_TEST_LOG_SUBSCRIBER";
        if std::env::var_os(CHILD).is_some() {
            let guard = install(
                &LoggingSettings::default(),
                &LogOverrides::default(),
                ProcessRole::Mcp,
            )
            .unwrap();
            assert!(guard.warning().is_none());
            tracing::info!(target: "deskdive::cli", "below_threshold");
            tracing::warn!(target: "deskdive::cli", "stderr_probe");
            let _ = std::panic::catch_unwind(|| panic!("private_payload"));
            guard.shutdown();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::tests::process_install_keeps_stdout_clean_and_excludes_panic_payloads",
                "--nocapture",
            ])
            .env_remove("RUST_LOG")
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.contains("stderr_probe"));
        assert!(stderr.contains("process_panic"));
        assert!(!stderr.contains("private_payload"));
        assert!(!stderr.contains("below_threshold"));
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("stderr_probe") && !stdout.contains("process_panic"));
    }
}
