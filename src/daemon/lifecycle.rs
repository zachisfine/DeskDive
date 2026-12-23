use serde::{Deserialize, Serialize};

use super::{GrantOwner, JobRef, UplinkCapabilities};
use crate::{
    config::{HudAnchor, HudStyle, SkinId, UplinkKind},
    control::{ActionPacing, ControlStatus, ExecutionMode},
    i18n::Locale,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceMetadata {
    pub pid: u32,
    pub nonce: uuid::Uuid,
    pub protocol_version: u32,
}

// Wire tags are exact. OS language detection would also accept a new region
// such as pt-PT as pt-BR. Only a reply may substitute English.
fn wire_locale(tag: &str, supported: &[Locale]) -> Option<Locale> {
    supported.iter().copied().find(|locale| locale.tag() == tag)
}

fn deserialize_locale_compat<'de, D>(deserializer: D) -> Result<Locale, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let tag = String::deserialize(deserializer)?;
    Ok(wire_locale(&tag, &Locale::ALL).unwrap_or(Locale::En))
}

fn deserialize_locale_patch<'de, D>(deserializer: D) -> Result<Option<Locale>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(tag) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    wire_locale(&tag, &Locale::ALL)
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("unsupported IPC locale"))
}

/// One coherent snapshot for the resident session's watch channel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSettings {
    pub revision: u64,
    pub mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub motion_trail: bool,
    pub skin: SkinId,
    #[serde(default, deserialize_with = "deserialize_locale_compat")]
    pub locale: Locale,
    pub hud_anchor: HudAnchor,
    pub hud_style: HudStyle,
    pub muted: bool,
}

impl RuntimeSettings {
    pub(super) fn legacy_locale(&self) -> Locale {
        use Locale::*;
        wire_locale(self.locale.tag(), &[En, ZhCn, Ja, Ko, Es, PtBr]).unwrap_or(En)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSettingsPatch {
    pub mode: Option<ExecutionMode>,
    pub pacing: Option<ActionPacing>,
    pub motion_trail: Option<bool>,
    pub skin: Option<SkinId>,
    #[serde(deserialize_with = "deserialize_locale_patch")]
    pub locale: Option<Locale>,
    pub hud_anchor: Option<HudAnchor>,
    pub hud_style: Option<HudStyle>,
    pub muted: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UplinkInfo {
    pub name: String,
    pub kind: UplinkKind,
    pub capabilities: UplinkCapabilities,
    pub active_job: Option<JobRef>,
    pub permission_pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerDelivery {
    Queued,
    Forwarded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SteerReceipt {
    pub job_ref: JobRef,
    pub delivery: SteerDelivery,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UplinkProgressEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UplinkProgressPage {
    pub job_ref: JobRef,
    pub entries: Vec<UplinkProgressEntry>,
    pub next_cursor: u64,
    pub finished: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    #[serde(default, skip_serializing_if = "crate::control::is_false")]
    pub prompt_report: bool,
    pub session: ControlStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub still_export: Option<crate::control::StillExportNotice>,
    pub grant_owner: Option<GrantOwner>,
    #[serde(default)]
    pub settings: RuntimeSettings,
    #[serde(default)]
    pub active_route: Option<String>,
    #[serde(default)]
    pub active_jobs: usize,
    #[serde(default)]
    pub permission_pending: bool,
    #[serde(default)]
    pub instance: Option<InstanceMetadata>,
    #[serde(default)]
    pub recording: crate::recording::RecordingStatus,
    #[serde(default)]
    pub watch: crate::daemon::WatchStatus,
    #[serde(default)]
    pub voice_device: crate::audio::VoiceDeviceState,
}
