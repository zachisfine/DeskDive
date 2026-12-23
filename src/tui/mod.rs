//! Four console views. All desktop authority remains with the local host.
mod models;
mod run;
mod setup;
mod tab;

use crate::{
    config::{
        AppConfig, CredentialsStore, EnvFileStore, HudAnchor, HudStyle, MemoryProfileId,
        QwenRegion, SecretSource, SkinId,
    },
    control::{ActionPacing, ExecutionMode, PauseCause, SessionState},
    daemon::{
        DaemonIpc, DaemonStatus, IpcRequest, IpcResponse, JobRef, RuntimeSettings,
        RuntimeSettingsPatch, UplinkCapabilities,
    },
    diagnostics::HudSelfCheck,
    i18n::{I18nCatalog, Locale, MsgKey as K},
    recording::RecordingState,
    telemetry::{
        HistoryRecord, JsonlLedger, UsageSummary,
        history::{HistoryAction, HistoryDescriptor, HistoryDisposition},
    },
};
use crossterm::event::KeyCode::{
    self, BackTab, Backspace, Char, Delete, Down, End, Enter, Esc, Home, Left, PageDown, PageUp,
    Right, Up,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
pub use run::{Action, run, run_with_session};
pub use setup::{Preset, Step, Wizard, WizardAction, detect_config};
use std::{
    cell::Cell,
    io,
    path::{Path, PathBuf},
};
pub use tab::Tab;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
const MODES: [ExecutionMode; 4] = [
    ExecutionMode::Standard,
    ExecutionMode::StepConfirm,
    ExecutionMode::DryRun,
    ExecutionMode::Guide,
];
const PACING: [ActionPacing; 3] = [
    ActionPacing::Calm,
    ActionPacing::Standard,
    ActionPacing::Fast,
];
const STILL_NOTICES: [K; 5] = [
    K::ReviewStillExport,
    K::StillExportSaving,
    K::StillExportSaved,
    K::StillExportFailed,
    K::StillExportUnavailable,
];
fn mode_keys(m: ExecutionMode) -> (K, K) {
    match m {
        ExecutionMode::Standard => (K::ModeStandard, K::ModeStdDesc),
        ExecutionMode::Guide => (K::ModeGuide, K::ModeGuideDesc),
        ExecutionMode::DryRun => (K::ModeDryRun, K::ModeDryRunDesc),
        ExecutionMode::StepConfirm => (K::ModeStepConfirm, K::ModeStepDesc),
    }
}
fn pacing_key(p: ActionPacing) -> K {
    match p {
        ActionPacing::Calm => K::PacingCalm,
        ActionPacing::Standard => K::PacingStandard,
        ActionPacing::Fast => K::PacingFast,
    }
}
fn region_key(r: QwenRegion) -> K {
    match r {
        QwenRegion::Beijing => K::SetupRegionBeijing,
        QwenRegion::Singapore => K::SetupRegionSg,
    }
}
fn state_key(state: SessionState) -> K {
    match state {
        SessionState::Ready => K::StatusReady,
        SessionState::Paused => K::StatusPausedShort,
        SessionState::Listening => K::StatusListening,
        SessionState::Running => K::StatusRunning,
        SessionState::Editing => K::StatusEditing,
        SessionState::Reviewing => K::StatusReviewing,
        SessionState::Terminated => K::StatusStopped,
    }
}
fn index<T: PartialEq>(values: &[T], current: &T) -> usize {
    values.iter().position(|v| v == current).unwrap_or_default()
}
fn navigate(key: KeyCode, i: &mut usize, len: usize, page: usize) -> bool {
    let last = len.saturating_sub(1);
    *i = match key {
        Up | BackTab => {
            if *i == 0 {
                last
            } else {
                *i - 1
            }
        }
        Down | KeyCode::Tab => {
            if *i >= last {
                0
            } else {
                *i + 1
            }
        }
        Home => 0,
        End => last,
        PageUp => i.saturating_sub(page),
        PageDown => i.saturating_add(page).min(last),
        _ => return false,
    };
    true
}

#[derive(Clone, Copy, Default)]
pub enum Palette {
    #[default]
    Inherit,
    Light,
    Dark,
}
#[derive(Clone, Copy, Default)]
pub struct Display {
    pub ascii: bool,
    pub no_color: bool,
    pub palette: Palette,
}
impl Display {
    pub fn detect() -> Self {
        use std::env::{var, var_os};
        let term = var("TERM").unwrap_or_default();
        // A code page or an unrecognized host does not establish glyph support.
        let legacy = cfg!(windows)
            && var_os("WT_SESSION").is_none_or(|s| s.is_empty())
            && !matches!(
                var("TERM_PROGRAM").as_deref(),
                Ok("vscode" | "WezTerm" | "mintty")
            );
        let ascii = legacy
            || matches!(term.as_str(), "dumb" | "ascii")
            || ["LC_ALL", "LC_CTYPE", "LANG"]
                .iter()
                .find_map(|k| var(k).ok().filter(|x| !x.is_empty()))
                .is_some_and(|x| {
                    matches!(x.as_str(), "C" | "POSIX") || x.to_ascii_uppercase().contains("ASCII")
                });
        let no_color = var_os("NO_COLOR").is_some_and(|s| !s.is_empty());
        let mut palette = Palette::Inherit;
        if !no_color && !ascii && matches!(var("COLORTERM").as_deref(), Ok("truecolor" | "24bit")) {
            let colors = var("COLORFGBG").unwrap_or_default();
            palette = match colors.rsplit(';').next() {
                Some("0" | "8") => Palette::Dark,
                Some("7" | "15") => Palette::Light,
                _ => Palette::Inherit,
            }
        }
        Self {
            ascii,
            no_color,
            palette,
        }
    }
    fn ui(self, locale: Locale) -> Ui {
        Ui {
            catalog: I18nCatalog::new(locale),
            display: self,
        }
    }
}
#[derive(Clone, Copy)]
struct Ui {
    catalog: I18nCatalog,
    display: Display,
}
impl Ui {
    fn text(self, key: K) -> &'static str {
        if self.display.ascii {
            self.catalog.ascii_text(key)
        } else {
            self.catalog.text(key)
        }
    }
    fn language(self, locale: Locale) -> &'static str {
        if self.display.ascii {
            locale.ascii_name()
        } else {
            locale.native_name()
        }
    }
    fn plain(self) -> bool {
        self.display.ascii || self.display.no_color
    }
    fn one_line(self, value: &str, width: usize) -> String {
        if value.width() <= width {
            return value.into();
        }
        let end = prefix(if self.plain() { "..." } else { "…" }, width);
        let visible = prefix(value, width.saturating_sub(end.width()));
        format!("{visible}{end}")
    }
    fn safe(self, raw: &str) -> String {
        let mut text = String::new();
        for c in raw.chars() {
            if c.is_control() || matches!(c, '□' | '�') || (self.display.ascii && !c.is_ascii())
            {
                text.push_str(&format!("\\u{{{:X}}}", c as u32));
            } else {
                text.push(c)
            }
        }
        text
    }
    fn style(self, secondary: bool, accent: bool) -> Style {
        let mut style = Style::default();
        if !self.plain() {
            let colors = match self.display.palette {
                Palette::Light => [
                    Color::Rgb(20, 21, 24),
                    Color::Rgb(83, 86, 92),
                    Color::Rgb(164, 59, 30),
                ],
                Palette::Dark => [
                    Color::Rgb(244, 241, 234),
                    Color::Rgb(194, 191, 184),
                    Color::Rgb(255, 182, 156),
                ],
                Palette::Inherit => return style,
            };
            style = style.fg(colors[if accent { 2 } else { usize::from(secondary) }]);
        }
        style
    }
}

// Byte offsets are always extended grapheme boundaries, even after an IME
// commits a combining character or several code points at once.
#[derive(Default)]
struct Editor {
    value: String,
    cursor: usize,
}
impl Editor {
    fn new(value: &str) -> Self {
        Self {
            value: value.into(),
            cursor: value.len(),
        }
    }
    fn insert(&mut self, text: &str) {
        if text.contains(char::is_control) {
            return;
        }
        self.value.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.cursor = self
            .value
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .find(|&i| i >= self.cursor)
            .unwrap_or(self.value.len());
    }
    fn key(&mut self, key: KeyCode) {
        let left = self.value[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i);
        let right = self.cursor
            + self.value[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len);
        match key {
            Char(c) => self.insert(&c.to_string()),
            Home => self.cursor = 0,
            End => self.cursor = self.value.len(),
            Left => self.cursor = left,
            Right => self.cursor = right,
            Backspace => {
                self.value.drain(left..self.cursor);
                self.cursor = left;
            }
            Delete => {
                self.value.drain(self.cursor..right);
            }
            _ => {}
        }
    }
    fn display(&self, ui: Ui, secret: bool, width: usize) -> String {
        let render = |s: &str| {
            if secret {
                (if ui.plain() { "*" } else { "•" }).repeat(s.graphemes(true).count())
            } else {
                ui.safe(s)
            }
        };
        let before = render(&self.value[..self.cursor]);
        let after = render(&self.value[self.cursor..]);
        let mut start = before.len();
        let mut remaining = width.saturating_sub(1);
        for (i, g) in before.grapheme_indices(true).rev() {
            if g.width() > remaining {
                break;
            }
            remaining -= g.width();
            start = i;
        }
        format!("{}_{}", &before[start..], prefix(&after, remaining))
    }
}
fn prefix(s: &str, mut width: usize) -> &str {
    for (i, g) in s.grapheme_indices(true) {
        if g.width() > width {
            return &s[..i];
        }
        width -= g.width();
    }
    s
}
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rest = text;
    let mut lines = vec![];
    while rest.width() > width {
        let fit = prefix(rest, width);
        if fit.is_empty() {
            break;
        }
        let split = fit
            .rfind(' ')
            .filter(|&i| i >= fit.len() / 2 && i > 0)
            .unwrap_or(fit.len());
        lines.push(rest[..split].into());
        rest = rest[split..].trim_start();
    }
    lines.push(rest.into());
    lines
}

#[derive(Default)]
struct Rows {
    width: usize,
    lines: Vec<Line<'static>>,
    focus: Option<usize>,
}
impl Rows {
    fn new(width: usize) -> Self {
        Self {
            width,
            ..Default::default()
        }
    }
    fn blank(&mut self) {
        self.lines.push(Line::default())
    }
    fn push(&mut self, text: impl AsRef<str>) {
        self.lines
            .extend(wrap(text.as_ref(), self.width).into_iter().map(Line::from));
    }
    fn heading(&mut self, text: impl AsRef<str>) {
        self.lines.extend(
            wrap(text.as_ref(), self.width)
                .into_iter()
                .map(|s| Line::styled(s, Style::default().bold())),
        );
    }
    fn item(&mut self, selected: bool, text: impl AsRef<str>) {
        if selected {
            self.focus = Some(self.lines.len());
        }
        for (i, s) in wrap(text.as_ref(), self.width.saturating_sub(2))
            .into_iter()
            .enumerate()
        {
            let lead = if selected && i == 0 { "> " } else { "  " };
            let style = if selected {
                Style::default().bold()
            } else {
                Style::default()
            };
            self.lines.push(Line::styled(format!("{lead}{s}"), style))
        }
    }
    fn pair(&mut self, label: &str, value: impl AsRef<str>) {
        let value = value.as_ref();
        let gap = self.width.saturating_sub(label.width() + value.width());
        if gap >= 2 {
            self.push(format!("{label}{}{value}", " ".repeat(gap)))
        } else {
            self.push(label);
            self.push(value)
        }
    }
    fn field(
        &mut self,
        selected: bool,
        label: &str,
        value: &str,
        editor: Option<&Editor>,
        secret: bool,
        ui: Ui,
    ) {
        let mut inset = if self.width >= 60 { 16 } else { 13 };
        if label.width() >= inset || self.width <= inset + 3 {
            self.item(selected, label);
            inset = 0;
        }
        let size = self.width.saturating_sub(2 + inset);
        let value = if let Some(e) = editor {
            e.display(ui, secret, size)
        } else {
            ui.safe(value)
        };
        let label = if inset > 0 {
            format!("{label}{}", " ".repeat(inset - label.width()))
        } else {
            String::new()
        };
        if inset == 0 {
            self.push(format!("  {value}"));
        } else {
            self.item(selected, format!("{label}{value}"));
        }
    }
    fn draw(self, frame: &mut Frame<'_>, rect: Rect, offset: &Cell<usize>, style: Style) {
        let height = usize::from(rect.height);
        let mut top = offset.get().min(self.lines.len().saturating_sub(height));
        if let Some(i) = self.focus {
            top = top.min(i).max((i + 1).saturating_sub(height));
        }
        offset.set(top);
        let visible = self
            .lines
            .into_iter()
            .skip(top)
            .take(height)
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(visible).style(style), rect);
    }
}

#[derive(Default)]
struct Scroll {
    top: Cell<usize>,
    page: Cell<usize>,
}
impl Scroll {
    fn by(&self, key: KeyCode) {
        let mut offset = self.top.get();
        match key {
            Up => offset = offset.saturating_sub(1),
            Down => offset = offset.saturating_add(1),
            End => offset = usize::MAX,
            Home => offset = 0,
            PageUp => offset = offset.saturating_sub(self.page.get()),
            PageDown => offset = offset.saturating_add(self.page.get()),
            _ => {}
        }
        self.top.set(offset)
    }
}

type Hint = (&'static str, K);
const BACK: Hint = ("Esc", K::TuiBack);
const SELECT: Hint = ("Enter", K::TuiSelect);
const EDIT_KEYS: [Hint; 3] = [
    ("Enter", K::TuiApplyField),
    ("Esc", K::Cancel),
    ("Left/Right", K::TuiMove),
];
struct Page {
    ui: Ui,
    columns: u16,
    width: usize,
    body: Rows,
    detail: Option<Rows>,
    hints: Vec<Hint>,
    notice: String,
}
impl Page {
    fn new(ui: Ui, columns: u16) -> Self {
        let width = usize::from(columns.saturating_sub(margin(columns) * 2));
        Self {
            ui,
            columns,
            width,
            body: Rows::new(width),
            detail: None,
            hints: vec![],
            notice: String::new(),
        }
    }
    fn split(&mut self) {
        let list = match self.columns {
            ..80 => return,
            80..112 => 28,
            _ => 38,
        };
        self.body.width = list;
        self.detail = Some(Rows::new(self.width - list - 4));
    }
    fn menu(&mut self, title: K, choices: impl IntoIterator<Item = String>, selected: usize) {
        self.body.heading(self.ui.text(title));
        self.body.blank();
        for (i, value) in choices.into_iter().enumerate() {
            self.body.item(i == selected, value)
        }
        self.hints.extend([SELECT, BACK])
    }
    fn draw(self, frame: &mut Frame<'_>, header: Line<'static>, scroll: &Scroll) {
        let area = frame.area();
        let x = margin(area.width);
        let rect = |y, w, h| Rect::new(x, y, w, h).intersection(area);
        let w = self.width as u16;
        let normal = self.ui.style(false, false);
        let quiet = self.ui.style(true, false);
        frame.render_widget(Paragraph::new(header).style(normal), rect(0, w, 1));
        let mut keys = String::new();
        for (k, label) in self.hints {
            let entry = format!("{k} {}", self.ui.text(label));
            let gap = if keys.is_empty() { "" } else { "   " };
            if keys.width() + gap.len() + entry.width() <= self.width {
                keys.push_str(gap);
                keys.push_str(&entry)
            }
        }
        let notes = self
            .notice
            .split('\n')
            .flat_map(|line| wrap(line, self.width))
            .map(Line::from)
            .collect::<Vec<_>>();
        let footer = area.height.saturating_sub(1);
        let y = footer.saturating_sub(notes.len() as u16);
        let h = y.saturating_sub(3);
        scroll.page.set(h.max(1).into());
        let list = self.body.width as u16;
        self.body.draw(frame, rect(2, list, h), &scroll.top, normal);
        if let Some(detail) = self.detail {
            let mut r = rect(2, detail.width as u16, h);
            r.x += w - r.width;
            detail.draw(frame, r, &Cell::default(), normal);
        }
        frame.render_widget(Paragraph::new(notes).style(quiet), rect(y, w, footer - y));
        frame.render_widget(Paragraph::new(keys).style(quiet), rect(footer, w, 1));
    }
}
fn margin(width: u16) -> u16 {
    if width >= 80 { 2 } else { 1 }
}

pub fn cost(s: &UsageSummary) -> String {
    price(
        s.known_micro_usd,
        s.has_unknown_pricing,
        Display::default().ui(Locale::En),
    )
}
fn price(amount: u64, unknown: bool, ui: Ui) -> String {
    let usd = format!("{}.{:06}", amount / 1_000_000, amount % 1_000_000);
    let amount = format!("{} USD", usd.trim_end_matches('0').trim_end_matches('.'));
    if !unknown {
        amount
    } else if amount == "0 USD" {
        ui.text(K::TuiCostUnknown).into()
    } else {
        ui.text(K::UsageSubtotal).replace("{amount}", &amount)
    }
}
fn utc_date(ms: u64) -> String {
    // Gregorian calendar in March-based 400-year eras, as in the ledger.
    let days = ms / 86_400_000 + 719468;
    let day = days % 146097;
    let y = (day - day / 1460 + day / 36524 - day / 146096) / 365;
    let ordinal = day - (365 * y + y / 4 - y / 100);
    let m = (5 * ordinal + 2) / 153;
    let d = ordinal - (153 * m + 2) / 5 + 1;
    let month = (m + 2) % 12 + 1;
    let year = days / 146097 * 400 + y + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{d:02}")
}
fn outcome(d: HistoryDisposition) -> K {
    use HistoryDisposition::*;
    match d {
        Planned => K::ActivityPlanned,
        Executed => K::ActivityExecuted,
        Verified => K::ActivityVerified,
        AppliedUnverified => K::ActivityUnverified,
        Blocked => K::ActivityBlocked,
        Cancelled => K::ActivityCancelled,
        Failed => K::ActivityFailed,
    }
}
fn history_line(record: &HistoryRecord, ui: Ui, detail: bool) -> String {
    let steps = record.steps.steps();
    let result = steps
        .last()
        .map_or_else(|| state_key(record.state), |s| outcome(s.disposition));
    let secs = record.timestamp_ms / 1000;
    let mut time = format!(
        "{:02}:{:02}:{:02}",
        secs / 3600 % 24,
        secs / 60 % 60,
        secs % 60
    );
    if detail {
        time.push_str(&format!(".{:03}", record.timestamp_ms % 1000));
    }
    format!(
        "{}  {}  {}  {} ms",
        time,
        ui.text(result),
        ui.text(K::ActivitySteps)
            .replace("{count}", &steps.len().to_string()),
        record.elapsed_ms
    )
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Connection {
    #[default]
    Checking,
    Stopped,
    Starting,
    Connected,
    Unavailable(K),
}
#[derive(Default)]
struct Activity {
    usage: bool,
    detail: bool,
    selected: usize,
    history_error: bool,
    usage_error: bool,
    detail_scroll: Scroll,
    usage_scroll: Scroll,
}
#[derive(Default, Clone, Copy, PartialEq)]
enum SystemPage {
    #[default]
    Preferences,
    Recording,
    Memory,
    Diagnostics,
}

// The daemon owns one active external job. Keep the cursor, text entry and
// delivery acknowledgement scoped to its identity, shared by both views.
struct UplinkJob {
    name: String,
    job_ref: JobRef,
    capabilities: UplinkCapabilities,
    cursor: u64,
    latest: Option<String>,
    draft: Option<Editor>,
    sending: bool,
}

impl UplinkJob {
    fn render(&self, body: &mut Rows, ui: Ui) {
        if self.capabilities.progress {
            let value = ui.safe(self.latest.as_deref().unwrap_or("..."));
            let label = ui.text(K::UplinkProgress);
            let room = body.width.saturating_sub(label.width() + 2);
            body.push(format!("{label}  {}", ui.one_line(&value, room)));
        }
        if let Some(draft) = &self.draft {
            body.field(true, ui.text(K::UplinkSteer), "", Some(draft), false, ui);
            body.focus = Some(body.lines.len() - 1);
        } else if self.capabilities.steer {
            let key = if self.sending { "..." } else { "Enter" };
            body.push(format!("[{key}] {}", ui.text(K::UplinkSteer)));
        }
    }
}
#[derive(Default)]
struct System {
    page: SystemPage,
    selected: usize,
    recording_field: usize,
    picker: Option<(K, usize)>,
    entry: usize,
    editing: Option<Editor>,
    forget: bool,
    confirm: bool,
    skins_error: bool,
    scroll: Scroll,
    checks: Checks,
}
#[derive(Default)]
struct Checks {
    running: bool,
    report: Option<HudSelfCheck>,
    error: Option<K>,
    auth: Option<Result<usize, String>>,
}
impl Checks {
    fn lines(&self, ui: Ui) -> Vec<String> {
        let mut lines = vec![];
        if self.running {
            lines.push(ui.text(K::CheckRunning).into());
        }
        if let Some(report) = self.report {
            for (k, passed) in [
                (K::CheckCapture, report.captured),
                (K::CheckHud, report.hud_visible),
                (K::CheckExclusion, report.capture_excluded),
                (K::CheckMonitor, report.monitor_healthy),
            ] {
                lines.push(format!(
                    "{}   {}",
                    ui.text(k),
                    ui.text(if passed {
                        K::CheckPassed
                    } else {
                        K::CheckFailed
                    })
                ))
            }
        }
        if let Some(k) = self.error {
            lines.push(ui.text(k).into())
        }
        if let Some(result) = &self.auth {
            lines.push(match result {
                Ok(n) => ui
                    .text(K::CheckAuthPassed)
                    .replace("{count}", &n.to_string()),
                Err(name) => ui
                    .text(K::CheckAuthFailed)
                    .replace("{name}", &ui.safe(name)),
            })
        }
        lines
    }
}
#[derive(Default)]
pub struct Console {
    pub tab: Tab,
    pub settings: RuntimeSettings,
    pub status: Option<DaemonStatus>,
    pub connection: Connection,
    pub display: Display,
    pub profile: MemoryProfileId,
    pub memory_revision: Option<crate::config::MemoryRevision>,
    pub entries: Vec<String>,
    pub usage: UsageSummary,
    pub history: Vec<HistoryRecord>,
    pub skins: Vec<SkinId>,
    pub notice: Option<K>,
    uplink: Option<UplinkJob>,
    models: models::Models,
    activity: Activity,
    system: System,
    scroll: [Scroll; 4],
}
impl Console {
    fn ui(&self) -> Ui {
        self.display.ui(self.settings.locale)
    }
    fn header(&self, width: u16) -> Line<'static> {
        let ui = self.ui();
        let mut line = Line::default();
        let titles = |compact| Tab::ALL.map(|tab| ui.text(tab.title_key(compact)));
        let mut names = titles(width < 80);
        let available = usize::from(width.saturating_sub(margin(width) * 2));
        let total = |names: [&str; 4]| names.iter().map(|s| s.width() + 4).sum::<usize>();
        if width >= 80 && total(names) > available {
            names = titles(true);
        }
        let gap = if width >= 112 { "  " } else { "" };
        if total(names) + 12 + gap.len() * 3 <= available && width >= 80 {
            line.push_span("DeskDive    ")
        }
        if total(names) > available {
            for (name, tab) in names.iter_mut().zip(Tab::ALL) {
                if self.tab != tab {
                    *name = ""
                }
            }
        }
        for (i, (name, tab)) in names.into_iter().zip(Tab::ALL).enumerate() {
            let active = tab == self.tab;
            let style = if active {
                Style::default().bold()
            } else {
                Style::default()
            };
            if i > 0 {
                line.push_span(gap)
            }
            line.push_span(if active { "[" } else { " " });
            line.push_span(Span::styled(
                (i + 1).to_string(),
                ui.style(false, active).patch(style),
            ));
            if !name.is_empty() {
                line.push_span(Span::styled(format!(" {name}"), style))
            }
            line.push_span(if active { "]" } else { " " });
        }
        line
    }
    pub fn render(&self, frame: &mut Frame<'_>) {
        let w = frame.area().width;
        let mut page = Page::new(self.ui(), w);
        let base = &self.scroll[self.tab as usize];
        let scroll = match self.tab {
            Tab::Live => {
                self.live(&mut page);
                base
            }
            Tab::Models => self.models.render(&mut page, base, self.uplink.as_ref()),
            Tab::Activity => self.activity(&mut page, base),
            Tab::System => self.system(&mut page, base),
        };
        if let Some(message) = self.notice {
            // A still result must not hide a simultaneous recording warning.
            if self.tab == Tab::Live && STILL_NOTICES.contains(&message) && !page.notice.is_empty()
            {
                page.notice.push('\n');
            } else {
                page.notice.clear();
            }
            page.notice.push_str(page.ui.text(message));
        }
        if self.uplink.as_ref().is_some_and(|job| job.draft.is_some()) {
            page.hints = EDIT_KEYS.to_vec();
        } else if self.root() {
            page.hints
                .extend([("Tab", K::TuiNextView), ("q", K::TuiClose)])
        }
        page.draw(frame, self.header(w), scroll);
    }
    fn root(&self) -> bool {
        match self.tab {
            Tab::Live => self.system.picker.is_none(),
            Tab::Models => self.models.root(),
            Tab::Activity => !self.activity.detail,
            Tab::System => {
                self.system.page == SystemPage::Preferences && self.system.picker.is_none()
            }
        }
    }
    fn live(&self, page: &mut Page) {
        let ui = page.ui;
        let t = |k| ui.text(k);
        let s = &self.settings;
        let body = &mut page.body;
        body.heading(t(K::LiveSession));
        body.blank();
        if self.connection == Connection::Connected
            && let Some(status) = &self.status
        {
            let paused = status.session.state == SessionState::Paused;
            if paused {
                let mut style = Style::default().bold();
                if !ui.plain() && matches!(ui.display.palette, Palette::Dark) {
                    style = style.fg(Color::Rgb(255, 211, 148));
                }
                let (full, short) = match (status.session.pause_cause, status.session.error_pause) {
                    (None, true) => (K::StatusPausedError, K::StatusPausedErrorShort),
                    (None, false) => (K::StatusPausedShort, K::StatusPausedShort),
                    _ => (K::StatusPaused, K::StatusPausedShort),
                };
                let label = if t(full).width() + 3 <= body.width {
                    t(full)
                } else {
                    t(short)
                };
                body.lines.push(Line::styled(format!("|| {label}"), style));
                if let Some(cause) = status.session.pause_cause
                    && cause != PauseCause::Operator
                {
                    body.push(ui.one_line(t(cause.message_key()), body.width));
                }
            } else {
                body.heading(t(state_key(status.session.state)));
            }
            if let Some(details) = &status.session.supervision {
                for key in details.messages() {
                    if key == K::ReviewUnknownFocus {
                        // Only the trusted review card receives the application name.
                        let app = format!("[{}]", t(K::DoctorDetailUnavailable));
                        body.push(t(key).replace("{application}", &app));
                    } else {
                        body.push(t(key));
                    }
                }
                if details.companion.enabled {
                    for (name, enabled) in [
                        ("allow_prompts", details.companion.allow_prompts),
                        ("voice_gate", details.companion.voice_gate),
                        ("allow_pointer_hint", details.companion.allow_pointer_hint),
                    ] {
                        body.push(format!(
                            "{name}  {}",
                            t(if enabled {
                                K::CliLabelYes
                            } else {
                                K::CliLabelNo
                            })
                        ));
                    }
                }
            }
            let mut jobs = t(K::PanelJobs).replace("{count}", &status.active_jobs.to_string());
            if let Some(job) = &self.uplink {
                jobs.push_str("   ");
                jobs.push_str(&ui.safe(&job.name));
            }
            body.push(jobs);
            if status.permission_pending {
                body.push(t(K::CardAgentPerm))
            }
            if let Some(job) = &self.uplink {
                job.render(body, ui);
            }
            body.blank();
            body.push(format!(
                "{}   {}",
                t(K::LiveActiveRoute),
                ui.safe(
                    status
                        .active_route
                        .as_deref()
                        .unwrap_or(t(K::PanelRouteNone))
                )
            ));
            body.push(t(if s.muted {
                K::PanelMicOff
            } else {
                K::PanelMicOn
            }));
            if let Some(state) = status.watch.ui_state() {
                body.push(format!("{}   {}", t(K::WatchRow), t(state)));
            }
            let rec = &status.recording;
            let mut value = rec.ui_status(t);
            if rec.is_active()
                && let Some(dir) = &rec.output_dir
            {
                value.push_str(if ui.plain() { " / " } else { " · " });
                value.push_str(&ui.safe(dir));
            }
            body.push(format!("{}   {value}", t(K::RecRow)));
            if let Some(reason) = rec.ui_notice() {
                page.notice = t(reason).into();
            }
            body.blank();
            for (k, label) in [
                if paused {
                    ("r", K::BtnResume)
                } else {
                    ("p", K::BtnPause)
                },
                (
                    "u",
                    if s.muted {
                        K::PanelMicUnmute
                    } else {
                        K::PanelMicMute
                    },
                ),
                ("x", K::BtnStop),
                ("m", K::PanelMode),
                ("c", K::PanelPacing),
            ] {
                let value = match k {
                    "m" => t(mode_keys(s.mode).0),
                    "c" => t(pacing_key(s.pacing)),
                    _ => "",
                };
                body.push(format!("[{k}] {}    {value}", t(label)))
            }
            if rec.state != RecordingState::Unavailable {
                body.push(format!(
                    "[v] {}",
                    t(if rec.is_active() {
                        K::RecStop
                    } else {
                        K::RecStart
                    })
                ));
            }
        } else {
            match self.connection {
                Connection::Stopped => {
                    body.heading(t(K::LiveStopped));
                    body.push(format!("[s] {}", t(K::LiveStart)));
                }
                Connection::Starting => body.heading(t(K::LiveStarting)),
                Connection::Unavailable(error) => {
                    body.heading(t(error));
                    body.push(format!("[r] {}", t(K::TuiRetry)));
                }
                _ => body.heading(t(K::LiveChecking)),
            }
            body.blank();
            body.push(t(K::LiveOfflineHint));
            body.blank();
            body.heading(t(if self.status.is_some() {
                K::LiveStale
            } else {
                K::LiveStartingSettings
            }));
            body.push(format!("{}    {}", t(K::PanelMode), t(mode_keys(s.mode).0)));
            body.push(format!(
                "{}    {}",
                t(K::PanelPacing),
                t(pacing_key(s.pacing))
            ));
            body.push(format!("{}    {}", t(K::RecRow), t(K::RecUnavailable)));
            body.blank();
            body.heading(t(K::LiveSavedRoute));
            self.models.saved_route(ui, body);
        }
        body.blank();
        body.heading(t(K::LiveLastRun));
        body.push(if self.activity.history_error {
            t(K::ActivityLedgerError).into()
        } else {
            self.history.first().map_or_else(
                || t(K::ActivityNoHistory).into(),
                |r| history_line(r, ui, false),
            )
        });
        if let Some((key, i)) = self.system.picker {
            self.picker(page, key, i)
        }
    }
    fn activity<'a>(&'a self, page: &mut Page, base: &'a Scroll) -> &'a Scroll {
        let ui = page.ui;
        let t = |k| ui.text(k);
        let body = &mut page.body;
        if self.activity.usage {
            let today = std::time::UNIX_EPOCH
                .elapsed()
                .unwrap_or_default()
                .as_millis() as u64;
            body.heading(format!(
                "{}    {}  {}",
                t(K::TabUsage),
                t(K::ActivityToday),
                utc_date(today)
            ));
            body.blank();
            let u = &self.usage;
            if self.activity.usage_error {
                body.push(t(K::ActivityLedgerError))
            } else if u.records == 0 {
                body.push(t(K::ActivityNoUsage))
            } else {
                body.pair(
                    t(K::UsageCost),
                    price(u.known_micro_usd, u.has_unknown_pricing, ui),
                );
                body.pair(t(K::UsageRecords), u.records.to_string());
                body.blank();
                for (label, n) in [
                    (K::UsageInput, u.input_tokens),
                    (K::UsageOutput, u.output_tokens),
                    (K::UsageTextIn, u.text_input_tokens),
                    (K::UsageImageIn, u.image_input_tokens),
                    (K::UsageAudioIn, u.audio_input_tokens),
                    (K::UsageTextOut, u.text_output_tokens),
                    (K::UsageAudioOut, u.audio_output_tokens),
                    (K::UsageCached, u.cached_tokens),
                    (K::UsageImagesSent, u.images_sent),
                    (K::UsageFramesSkipped, u.frames_skipped),
                    (K::UsageBytesAvoided, u.bytes_avoided),
                    (K::UsageDecisionsSaved, u.decider_calls_saved),
                ] {
                    body.pair(t(label), n.to_string())
                }
                for route in &u.by_route {
                    body.blank();
                    body.heading(format!(
                        "{}   {} / {}",
                        models::role_label(&route.role, ui),
                        ui.safe(&route.provider),
                        ui.safe(&route.model)
                    ));
                    body.pair(
                        t(K::UsageCost),
                        price(route.known_micro_usd, route.has_unknown_pricing, ui),
                    );
                    for (k, n) in [
                        (K::UsageInput, route.input_tokens),
                        (K::UsageOutput, route.output_tokens),
                        (K::UsageCached, route.cached_tokens),
                    ] {
                        body.pair(t(k), n.to_string())
                    }
                }
            }
            page.hints.push(("h", K::TabHistory));
            return &self.activity.usage_scroll;
        }
        body.heading(format!("{}    {}", t(K::TabHistory), t(K::ActivityRecent)));
        body.blank();
        if self.activity.history_error {
            body.push(t(K::ActivityLedgerError))
        } else if self.history.is_empty() {
            body.push(t(K::ActivityNoHistory))
        } else if self.activity.detail
            && let Some(record) = self.history.get(self.activity.selected)
        {
            body.heading(utc_date(record.timestamp_ms));
            body.push(history_line(record, ui, true));
            body.blank();
            for (i, step) in record.steps.steps().iter().enumerate() {
                use HistoryAction::*;
                let action = match step.action {
                    Move => K::ReviewMove,
                    Click => K::ActivityClick,
                    Drag => K::ReviewDrag,
                    Scroll => K::ActivityScroll,
                    Key => K::ActivityKey,
                    Text => K::ActivityText,
                    Wait => K::ActivityWait,
                    Inspect => K::ActivityInspect,
                    Launch => K::ActivityLaunch,
                    Focus => K::ReviewFocusWindow,
                };
                let mut label = format!(
                    "{}. {}   {}   +{} ms",
                    i + 1,
                    t(action),
                    t(outcome(step.disposition)),
                    step.offset_ms
                );
                if step.descriptor != HistoryDescriptor::NonSpatial {
                    label.push_str(&format!(
                        "   {}",
                        t(K::ReviewDisplay)
                            .replace("{number}", &(u64::from(step.display_ref) + 1).to_string())
                    ))
                }
                for (flag, k) in [
                    (step.confirmed, K::ActivityConfirmed),
                    (step.dry_run, K::ModeDryRun),
                ] {
                    if flag {
                        label.push_str("   ");
                        label.push_str(t(k));
                    }
                }
                body.push(label)
            }
            page.hints.extend([BACK, ("r", K::ActivityReplay)]);
            return &self.activity.detail_scroll;
        } else {
            let mut previous = None;
            for (i, record) in self.history.iter().enumerate() {
                let day = record.timestamp_ms / 86_400_000;
                if previous != Some(day) {
                    body.heading(utc_date(record.timestamp_ms));
                    previous = Some(day)
                }
                body.item(i == self.activity.selected, history_line(record, ui, false))
            }
            page.hints.push(("Enter", K::TuiDetails))
        }
        page.hints.push(("u", K::TabUsage));
        if !self.history.is_empty() {
            page.hints.push(("r", K::ActivityReplay))
        }
        base
    }
}
