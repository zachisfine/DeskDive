//! Human-facing text keys. Machine protocol identifiers stay locale-independent.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub mod catalog;
pub mod measure;
pub use measure::{measure_button_size, measure_width, wrap_text};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Locale {
    #[default]
    En,
    ZhCn,
    Ja,
    Ko,
    Es,
    PtBr,
    Ru,
    De,
}

impl Locale {
    pub const ALL: [Self; 8] = [
        Self::En,
        Self::ZhCn,
        Self::Ja,
        Self::Ko,
        Self::Es,
        Self::PtBr,
        Self::Ru,
        Self::De,
    ];

    pub fn tag(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
            Self::Ja => "ja",
            Self::Ko => "ko",
            Self::Es => "es",
            Self::PtBr => "pt-BR",
            Self::Ru => "ru",
            Self::De => "de",
        }
    }

    pub fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhCn => "简体中文",
            Self::Ja => "日本語",
            Self::Ko => "한국어",
            Self::Es => "Español",
            Self::PtBr => "Português (BR)",
            Self::Ru => "Русский",
            Self::De => "Deutsch",
        }
    }

    pub fn ascii_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhCn => "Chinese (CN)",
            Self::Ja => "Japanese",
            Self::Ko => "Korean",
            Self::Es => "Spanish",
            Self::PtBr => "Portuguese (BR)",
            Self::Ru => "Russian",
            Self::De => "German",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        let tag = tag.trim().split(['.', '@']).next()?;
        match tag.split(['-', '_']).next()?.to_ascii_lowercase().as_str() {
            "en" => Some(Self::En),
            "zh" => Some(Self::ZhCn),
            "ja" => Some(Self::Ja),
            "ko" => Some(Self::Ko),
            "es" => Some(Self::Es),
            "pt" => Some(Self::PtBr),
            "ru" => Some(Self::Ru),
            "de" => Some(Self::De),
            _ => None,
        }
    }

    pub fn detect_system() -> Self {
        sys_locale::get_locale()
            .as_deref()
            .and_then(Self::from_tag)
            .unwrap_or_default()
    }
}

impl Serialize for Locale {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.tag())
    }
}

impl<'de> Deserialize<'de> for Locale {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tag = String::deserialize(deserializer)?;
        Self::from_tag(&tag)
            .ok_or_else(|| serde::de::Error::custom(format!("Unsupported locale tag: {tag}")))
    }
}

macro_rules! msg_keys {
    ($($variant:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum MsgKey {
            $($variant,)+
        }

        impl MsgKey {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];
        }
    };
}

msg_keys! {
    // 44 preserved keys
    Confirm,
    Cancel,
    Ready,
    StatusReady,
    StatusListening,
    StatusRunning,
    StatusPaused,
    StatusStopped,
    BtnConfirm,
    BtnCancel,
    BtnStop,
    BtnPause,
    BtnResume,
    BtnAllowOnce,
    BtnDeny,
    HintDoubleEsc,
    HintAutoCancel,
    ErrDrift,
    ModeGuide,
    ModeStandard,
    ModeGuideDesc,
    ModeDryRunDesc,
    ModeStepDesc,
    PacingCalm,
    PacingStandard,
    PacingFast,
    PanelResetSession,
    PanelSkin,
    PanelLanguage,
    PanelOpenConsole,
    TabLive,
    SelfCheckBtn,
    PlaceholderInput,
    PhaseThinking,
    PhaseLocating,
    PhaseMoving,
    PhaseClicking,
    PhaseDragging,
    PhaseScrolling,
    PhaseTyping,
    PhaseChecking,
    TuiMemoryAdd,
    TuiMemoryForget,
    TuiMemoryReload,
    // 32 updated keys
    StatusEditing,
    StatusReviewing,
    CardAgentPerm,
    PanelOpenPerm,
    PanelMicMute,
    PanelSkinDefault,
    PanelQuit,
    BtnReplay,
    ReplayHint,
    ModeStepConfirm,
    ModeDryRun,
    ModeStdDesc,
    SetupTitle,
    SetupStep1,
    SetupStep2,
    SetupStep2Skip,
    SetupStep3,
    SetupDashscopeRegion,
    SetupRegionBeijing,
    SetupRegionSg,
    SelfCheckOk,
    TuiConfiguredEnv,
    TuiConfiguredFile,
    TuiMissing,
    TuiDoctorAuth,
    TuiCostUnknown,
    TabLiveCompact,
    TabSettings,
    TabUsage,
    TabHistory,
    TabDiagnostics,
    TabMemory,
    // 249 added keys — Desktop chrome and selectors
    StatusPausedShort,
    StatusMicMuted,
    PanelTitle,
    PanelMode,
    PanelPacing,
    PanelMicOn,
    PanelMicOff,
    PanelMicUnmute,
    PanelTrayOnly,
    PanelShowHud,
    PanelRouteNone,
    PanelJobs,
    PanelReplayBusy,
    PanelNoTrace,
    HudStyle,
    HudPill,
    HudCompanion,
    HudAnchor,
    HudTopLeft,
    HudTopRight,
    HudMiddleLeft,
    HudMiddleRight,
    HudBottomLeft,
    HudBottomRight,
    SkinUnavailable,
    SkinDiscoveryFailed,
    // Trusted cards and action names
    ReviewMove,
    ReviewClick,
    ReviewDrag,
    ReviewScroll,
    ReviewKey,
    ReviewText,
    ReviewPaste,
    ReviewPasteText,
    ReviewWait,
    ReviewLaunchApp,
    ReviewOpenUrl,
    ReviewFocusWindow,
    ReviewBlock,
    ReviewLeftButton,
    ReviewRightButton,
    ReviewMiddleButton,
    ReviewDisplay,
    ReviewPoint,
    ReviewVector,
    ReviewEffect,
    ReviewClickHint,
    ReviewUplink,
    ReviewRequestUntitled,
    // Navigation, editing and state
    TabModels,
    TabModelsCompact,
    TabActivity,
    TabActivityCompact,
    TabSystem,
    TabSystemCompact,
    TuiNextView,
    TuiSelect,
    TuiMove,
    TuiDetails,
    TuiBack,
    TuiClose,
    TuiSave,
    TuiSaved,
    TuiDiscard,
    TuiKeepEditing,
    TuiUnsaved,
    TuiApplyField,
    TuiRetry,
    TuiOn,
    TuiOff,
    TuiDefault,
    TuiBusy,
    TuiUnavailable,
    TuiPermissionDenied,
    TuiTimedOut,
    TuiInvalidConfig,
    TuiConfigUnreadable,
    TuiConfigConflict,
    TuiMigrationRequired,
    TuiSaveFailed,
    TuiModeLocalOnly,
    TuiResetDone,
    TuiResetBlocked,
    TuiMemoryEmpty,
    TuiMemoryConflict,
    TuiMemoryRejected,
    TuiMemoryProfile,
    // Live and setup
    LiveSession,
    LiveChecking,
    LiveStopped,
    LiveStart,
    LiveStarting,
    LiveStartFailed,
    LiveOfflineHint,
    LiveNeedsDaemon,
    LiveNeedsModel,
    LiveStartingSettings,
    LiveSavedRoute,
    LiveActiveRoute,
    LiveLastRun,
    LiveStale,
    LiveUplinkIdle,
    SetupCustom,
    SetupDetectedAcp,
    SetupFinish,
    SetupExistingKey,
    SetupConflict,
    SetupModelLater,
    // Models and keys
    ModelsProviders,
    ModelsRoles,
    ModelsUplinks,
    ModelsAdd,
    ModelsEdit,
    ModelsDelete,
    ModelsDeletePrompt,
    ModelsInUse,
    ModelsUsedBy,
    ModelsName,
    ModelsProtocol,
    ModelsEndpoint,
    ModelsModelId,
    ModelsThinking,
    ModelsWorkspace,
    ModelsApiKey,
    ModelsBind,
    ModelsOverride,
    ModelsInherit,
    ModelsNextStart,
    ModelsRequired,
    ModelsNameTaken,
    ModelsInvalidEndpoint,
    ModelsInvalidWorkspace,
    ModelsInvalidRoute,
    ModelsKeyless,
    ModelsKeySet,
    ModelsKeyReplace,
    ModelsKeyRemove,
    ModelsKeyShared,
    ModelsKeyOverride,
    ModelsKeyInvalid,
    ModelsKeyError,
    ModelsKeyRemoved,
    ModelsKeyPartial,
    RoleBrain,
    RoleDecide,
    RoleMotor,
    RoleVerify,
    RoleSpeech,
    RouteDisabled,
    RouteLocal,
    RouteDirect,
    RouteOs,
    RoutePassthrough,
    // Protocol labels in PROVIDER_KINDS order
    ProtocolOpenAiCompat,
    ProtocolOpenAiRealtime,
    ProtocolOpenAiResponses,
    ProtocolAnthropic,
    ProtocolDeepSeekChat,
    ProtocolGeminiLive,
    ProtocolGeminiHttp,
    ProtocolQwenRealtime,
    ProtocolOllama,
    ProtocolSglangOmni,
    ProtocolSystemOne,
    ProtocolOpenAiDecisions,
    ProtocolOpenAiTranscribe,
    ProtocolOpenAiGrounding,
    ProtocolVlaMsgpack,
    ProtocolAggregate,
    // Probe, diagnostics and human management results
    ProbeTest,
    ProbeRunning,
    ProbeScope,
    ProbeReachable,
    ProbeLatency,
    ProbeAuthRequired,
    ProbeDns,
    ProbeTcp,
    ProbeTls,
    ProbeHttp,
    ProbeStatus,
    ProbeWebSocket,
    ProbeUnsupported,
    CheckCapture,
    CheckHud,
    CheckExclusion,
    CheckMonitor,
    CheckApproval,
    CheckPassed,
    CheckFailed,
    CheckUnavailable,
    CheckRunning,
    CheckDisplayMissing,
    CheckWaylandLimited,
    CheckGnomeLimited,
    CheckDesktopAccess,
    CheckAuthPassed,
    CheckAuthFailed,
    CliConfiguration,
    CliMigrationPreview,
    CliMigrationApplied,
    CliCredentials,
    CliStatus,
    CliProvider,
    CliModel,
    CliRole,
    CliResult,
    CliBlocked,
    CliUsageError,
    CliRuntimeError,
    // Activity and replay
    ActivityToday,
    ActivityRecent,
    ActivityNoHistory,
    ActivityNoUsage,
    ActivityLedgerError,
    ActivityElapsed,
    ActivitySteps,
    ActivityConfirmed,
    ActivityPlanned,
    ActivityExecuted,
    ActivityVerified,
    ActivityUnverified,
    ActivityBlocked,
    ActivityCancelled,
    ActivityFailed,
    ActivityKey,
    ActivityText,
    ActivityClick,
    ActivityScroll,
    ActivityWait,
    ActivityInspect,
    ActivityLaunch,
    ActivityReplay,
    ActivityNoGeometry,
    ActivityTraceMissing,
    ActivityReplayUnavailable,
    UsageCost,
    UsageSubtotal,
    UsageRecords,
    UsageInput,
    UsageOutput,
    UsageTextIn,
    UsageImageIn,
    UsageAudioIn,
    UsageTextOut,
    UsageAudioOut,
    UsageCached,
    UsageImagesSent,
    UsageFramesSkipped,
    UsageBytesAvoided,
    UsageDecisionsSaved,
    // v0.4.x Recording controls & status (17)
    RecRow,
    RecStart,
    RecStop,
    RecActive,
    RecOff,
    RecUnavailable,
    RecIncludeHud,
    RecDir,
    RecDiskLimit,
    RecDiskLimitOff,
    RecDiskFull,
    RecNoFfmpeg,
    RecProtectedPaused,
    RecCleanUnsupported,
    RecNoticeStarted,
    RecNoticeStopped,
    RecNoticeFailed,
    // v0.4.x Watcher passive status (6)
    WatchRow,
    WatchIdle,
    WatchActive,
    WatchMatched,
    WatchLocalOnly,
    WatchUnavailable,
    // v0.4.x ACP progress & steering (5)
    UplinkProgress,
    UplinkSteer,
    UplinkSteerQueued,
    UplinkSteerForwarded,
    UplinkSteerFailed,
    // v0.4.x Typed doctor & CLI human labels (41)
    DoctorTitle,
    DoctorStatusOk,
    DoctorStatusMissing,
    DoctorFixPrefix,
    DoctorCheckDesktop,
    DoctorCheckDisplay,
    DoctorCheckDisplayControl,
    DoctorCheckInputMonitor,
    DoctorCheckInputInjection,
    DoctorCheckCaptureExclusion,
    DoctorCheckHudScale,
    DoctorCheckMonitor,
    DoctorCheckCredentials,
    DoctorCheckEndpoint,
    DoctorCheckRealtimeAuth,
    DoctorCheckRecording,
    DoctorDetailAvailable,
    DoctorDetailUnavailable,
    DoctorDetailActive,
    DoctorDetailPresent,
    DoctorDetailMissing,
    DoctorDetailConnected,
    CliLabelState,
    CliLabelPid,
    CliLabelLogs,
    CliLabelHost,
    CliLabelPath,
    CliLabelChanged,
    CliLabelBackup,
    CliLabelProfile,
    CliLabelEntries,
    CliLabelJob,
    CliLabelRoute,
    CliLabelRecording,
    CliLabelElapsed,
    CliLabelFile,
    CliLabelDirectory,
    CliLabelError,
    CliLabelDetail,
    CliLabelYes,
    CliLabelNo,
    // v0.4.2 Pause, review, pointing, sharing, still export, brain, remote desktop (24)
    PausePhysicalInput,
    PauseExternalInput,
    PauseMonitorLost,
    PauseNoProgress,
    ReviewFocusChanged,
    ReviewDisplayChanged,
    ReviewTargetChanged,
    ReviewEvidenceUnavailable,
    ReviewExpired,
    ReviewWithdrawn,
    ReviewAuthorityLost,
    ReviewEntryBlocked,
    PointingActive,
    ReviewUnknownFocus,
    ShareAnnotationsActive,
    ShareAnnotationsUnavailable,
    ReviewStillExport,
    StillExportSaving,
    StillExportSaved,
    StillExportFailed,
    StillExportUnavailable,
    BrainUnavailable,
    DoctorCheckRemoteDesktop,
    DoctorDetailDeviceTypes,
    // v0.5.0 Frame Tap, external status, companion gate, local policy (22)
    FrameTapLiveBadge,
    FrameTapSharing,
    FrameTapRevoked,
    ExternalWorking,
    ExternalHeld,
    ExternalReleasePending,
    ConfirmationUnavailable,
    HudAutoHidden,
    CompanionConnected,
    CompanionDisconnected,
    SpeechGateOpen,
    SpeechGateClosed,
    SpeechGateStale,
    PolicyAppNotAllowed,
    PolicyUrlHostNotAllowed,
    PolicyActionNotAllowed,
    PolicyIdentityUnavailable,
    PolicyProtectedEntry,
    PolicyEntryEvidenceRequired,
    PolicyExternalDenied,
    PolicyEvaluatorUnavailable,
    PolicyExpired,
    PolicyReviewActionRestricted,
    PolicyReviewEvaluatorRequested,
    LogClientOverrideNotice,
    StatusPausedError,
    StatusPausedErrorShort,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct I18nCatalog {
    pub locale: Locale,
}

impl I18nCatalog {
    pub fn new(locale: Locale) -> Self {
        Self { locale }
    }

    pub fn detect() -> Self {
        Self::new(Locale::detect_system())
    }

    pub fn from_tag(tag: &str) -> Self {
        Self {
            locale: Locale::from_tag(tag).unwrap_or_default(),
        }
    }

    pub fn text(&self, key: MsgKey) -> &'static str {
        catalog::lookup(self.locale, key)
    }

    pub fn ascii_text(&self, key: MsgKey) -> &'static str {
        catalog::lookup_ascii(self.locale, key)
    }

    pub fn format_auto_cancel(&self, secs: u64) -> String {
        self.text(MsgKey::HintAutoCancel)
            .replacen("{}", &secs.to_string(), 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use unicode_width::UnicodeWidthStr;

    fn slots(s: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{'
                && let Some(end) = bytes[i..].iter().position(|&b| b == b'}')
            {
                out.insert(s[i..=i + end].to_string());
                i += end + 1;
                continue;
            }
            i += 1;
        }
        out
    }

    #[test]
    fn all_446_keys_have_clean_translations_and_ascii_fallbacks() {
        assert_eq!(Locale::ALL.len(), 8);
        assert_eq!(MsgKey::ALL.len(), 446);
        for &key in MsgKey::ALL {
            let expected_slots = slots(I18nCatalog::new(Locale::En).text(key));
            for locale in Locale::ALL {
                let c = I18nCatalog::new(locale);
                let u = c.text(key);
                let a = c.ascii_text(key);
                assert!(!u.trim().is_empty(), "{locale:?} {key:?} empty");
                assert!(!a.trim().is_empty(), "{locale:?} {key:?} ascii empty");
                assert!(
                    !u.contains(['`', '—', '!', '！']),
                    "{locale:?} {key:?}: {u:?}"
                );
                assert!(
                    !a.contains(['`', '—', '!', '！']),
                    "{locale:?} {key:?} ascii: {a:?}"
                );
                assert!(
                    a.bytes().all(|b| (0x20..=0x7E).contains(&b)),
                    "{locale:?} {key:?} non-ASCII byte in {a:?}"
                );
                assert_eq!(slots(u), expected_slots, "slot mismatch {locale:?} {key:?}");
                assert_eq!(
                    slots(a),
                    expected_slots,
                    "ascii slot mismatch {locale:?} {key:?}"
                );
            }
        }
        for key in [
            MsgKey::TabLiveCompact,
            MsgKey::TabModelsCompact,
            MsgKey::TabActivityCompact,
            MsgKey::TabSystemCompact,
        ] {
            for locale in Locale::ALL {
                let c = I18nCatalog::new(locale);
                assert!(
                    c.text(key).width() <= 10,
                    "{locale:?} {key:?} > 10 cells: {:?}",
                    c.text(key)
                );
                assert!(
                    c.ascii_text(key).width() <= 10,
                    "{locale:?} {key:?} ascii > 10 cells: {:?}",
                    c.ascii_text(key)
                );
            }
        }
    }
}
