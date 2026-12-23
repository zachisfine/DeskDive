//! Registration formats for the compiled host table.
use super::{
    HostKind, edit_copilot_json, edit_json, edit_opencode_json, edit_standard_json, edit_toml,
};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostFormat {
    StandardJson,
    CopilotJson,
    OpenCodeJson,
    CodexToml,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostDescriptor {
    pub host: HostKind,
    pub format: HostFormat,
    pub relative_path: &'static str,
}

const HOST_DESCRIPTORS: &[HostDescriptor] = &[
    HostDescriptor {
        host: HostKind::ClaudeCode,
        format: HostFormat::StandardJson,
        relative_path: ".claude.json",
    },
    HostDescriptor {
        host: HostKind::Codex,
        format: HostFormat::CodexToml,
        relative_path: ".codex/config.toml",
    },
    HostDescriptor {
        host: HostKind::OpenCode,
        format: HostFormat::OpenCodeJson,
        relative_path: ".config/opencode/opencode.json",
    },
    HostDescriptor {
        host: HostKind::Cursor,
        format: HostFormat::StandardJson,
        relative_path: ".cursor/mcp.json",
    },
    HostDescriptor {
        host: HostKind::Antigravity,
        format: HostFormat::StandardJson,
        relative_path: ".gemini/config/mcp_config.json",
    },
    HostDescriptor {
        host: HostKind::GithubCopilot,
        format: HostFormat::CopilotJson,
        relative_path: ".copilot/mcp-config.json",
    },
];

impl HostKind {
    fn descriptor(self) -> &'static HostDescriptor {
        HOST_DESCRIPTORS
            .iter()
            .find(|descriptor| descriptor.host == self)
            .expect("every HostKind has a descriptor")
    }

    /// Resolve the config file: an explicit override wins, else the host default.
    pub(super) fn config_path(self, host_config: Option<&Path>) -> io::Result<PathBuf> {
        let home = std::env::home_dir();
        if self == HostKind::GithubCopilot {
            return super::copilot_config_path(
                host_config,
                std::env::var_os("COPILOT_HOME").as_deref(),
                home.as_deref(),
            );
        }
        match host_config {
            Some(path) => Ok(path.to_owned()),
            None => Ok(home
                .ok_or_else(|| io::Error::other("home directory unavailable"))?
                .join(self.descriptor().relative_path)),
        }
    }

    pub fn default_path(self) -> io::Result<PathBuf> {
        self.config_path(None)
    }
}

pub(super) fn edit(
    host: HostKind,
    original: Option<&str>,
    binary: Option<&str>,
) -> io::Result<Option<String>> {
    let edit = match host.descriptor().format {
        HostFormat::CodexToml => return edit_toml(original.unwrap_or_default(), binary),
        HostFormat::StandardJson => edit_standard_json,
        HostFormat::CopilotJson => edit_copilot_json,
        HostFormat::OpenCodeJson => edit_opencode_json,
    };
    edit_json(original.unwrap_or("{}"), binary, edit)
}

#[test]
fn every_cli_host_has_one_descriptor_with_its_original_format_and_path() {
    use HostFormat::*;
    use clap::ValueEnum;

    let hosts = HostKind::value_variants();
    assert_eq!(HOST_DESCRIPTORS.len(), hosts.len());
    for &host in hosts {
        let expected = match host {
            HostKind::ClaudeCode => (StandardJson, ".claude.json"),
            HostKind::Codex => (CodexToml, ".codex/config.toml"),
            HostKind::OpenCode => (OpenCodeJson, ".config/opencode/opencode.json"),
            HostKind::Cursor => (StandardJson, ".cursor/mcp.json"),
            HostKind::Antigravity => (StandardJson, ".gemini/config/mcp_config.json"),
            HostKind::GithubCopilot => (CopilotJson, ".copilot/mcp-config.json"),
        };
        let descriptor = host.descriptor();
        assert_eq!((descriptor.format, descriptor.relative_path), expected);
    }
}
