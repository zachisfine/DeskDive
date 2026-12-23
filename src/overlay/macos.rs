//! AppKit objects stay on the process main thread. Only owned pixels, input
//! events and acknowledgements cross the native overlay worker boundary.
use super::native::{ImeEdit, UiInput};
use std::ops::Range;
#[cfg(target_os = "macos")]
use {
    super::{native::Surfaces, *},
    crate::desktop::{
        CoordinateMapper,
        macos::{Screen, objc::Pool, screens},
    },
    appkit::{Application, Windows},
    std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::Duration,
    },
    tiny_skia::Pixmap,
    wake::Signal,
};

#[cfg(target_os = "macos")]
mod viewport;
#[cfg(target_os = "macos")]
mod wake;
#[cfg(target_os = "macos")]
type Wake = Arc<dyn Fn() + Send + Sync>;

#[cfg(target_os = "macos")]
mod appkit;

#[cfg(target_os = "macos")]
type Task = Box<dyn FnOnce(&mut Option<Windows>) + Send>;
#[cfg(target_os = "macos")]
static MAIN: Mutex<Option<mpsc::Sender<Task>>> = Mutex::new(None);

#[cfg(target_os = "macos")]
/// macOS CLI entry point for commands that need the HUD. Invoke on the process
/// main thread, constructing the async runtime inside the supplied closure.
pub fn run_with_appkit<T: Send + 'static>(
    run: impl FnOnce() -> T + Send + 'static,
) -> Result<T, OverlayError> {
    let _pool = Pool::new();
    let app = Application::launch()?;
    let (tx, rx) = mpsc::channel();
    *MAIN.lock().unwrap() = Some(tx);
    // Set the flag before posting, including during panic unwinding. Thread
    // is_finished() can still be false when the final event is consumed.
    struct Finished(Arc<AtomicBool>);
    impl Drop for Finished {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            appkit::post_wake();
        }
    }
    let done = Arc::new(AtomicBool::new(false));
    let finished = Finished(done.clone());
    let worker = std::thread::spawn(move || {
        let _finished = finished;
        run()
    });
    let mut windows = None;
    loop {
        let _pool = Pool::new();
        while let Ok(task) = rx.try_recv() {
            task(&mut windows);
        }
        if done.load(Ordering::Acquire) {
            break;
        }
        app.pump(windows.as_mut());
    }
    MAIN.lock().unwrap().take();
    while let Ok(task) = rx.try_recv() {
        task(&mut windows);
    }
    drop(windows);
    NativeOverlay::clear_status_items();
    worker
        .join()
        .map_err(|_| OverlayError::Backend("run_with_appkit worker".into()))
}

#[cfg(target_os = "macos")]
impl NativeOverlay {
    pub(crate) fn wake_hover() {
        appkit::post_wake();
    }

    pub(crate) fn dispatch_appkit(task: impl FnOnce() + Send + 'static) -> bool {
        let Some(tx) = MAIN.lock().unwrap().clone() else {
            return false;
        };
        if tx.send(Box::new(move |_| task())).is_err() {
            return false;
        }
        appkit::post_wake();
        true
    }
}

#[cfg(target_os = "macos")]
pub(super) struct Panels {
    sender: mpsc::Sender<Task>,
    signal: Arc<Signal>,
    layout: Option<(Rect, Vec<crate::desktop::MonitorInfo>)>,
    displays: std::cell::RefCell<Vec<appkit::Display>>,
    canvas_reset: bool,
    draft: String,
    marked: Option<ImeEdit>,
    caret: usize,
}

#[cfg(target_os = "macos")]
struct Frame {
    screens: Vec<Screen>,
    dock: appkit::Display,
    pill_input: Option<InputShape>,
    panel_input: Option<InputShape>,
    face: FaceKind,
    workspace: Rect,
    rebuild: bool,
    patches: Vec<(Rect, Pixmap)>,
    pill: Pixmap,
    pill_bounds: Rect,
    pill_dirty: bool,
    candidate: Option<Rect>,
    panel: Option<(Pixmap, Rect)>,
    panel_dirty: bool,
}

#[cfg(target_os = "macos")]
fn disconnected() -> OverlayError {
    OverlayError::Unavailable("run_with_appkit".into())
}

#[cfg(target_os = "macos")]
impl Panels {
    pub(super) fn new() -> Result<Self, OverlayError> {
        let sender = MAIN.lock().unwrap().clone().ok_or_else(disconnected)?;
        let signal = Arc::new(Signal::default());
        let events = signal.clone();
        Self::dispatch(&sender, move |windows| {
            if windows.is_some() {
                return Err(OverlayError::Unavailable("NSPanel (duplicate)".into()));
            }
            *windows = Some(Windows::new(events)?);
            Ok(())
        })?;
        Ok(Self {
            sender,
            signal,
            layout: None,
            displays: Default::default(),
            canvas_reset: false,
            draft: String::new(),
            marked: None,
            caret: 0,
        })
    }

    fn dispatch<T: Send + 'static>(
        sender: &mpsc::Sender<Task>,
        task: impl FnOnce(&mut Option<Windows>) -> Result<T, OverlayError> + Send + 'static,
    ) -> Result<T, OverlayError> {
        let (tx, rx) = mpsc::channel();
        sender
            .send(Box::new(move |windows| {
                let _ = tx.send(task(windows));
            }))
            .map_err(|_| disconnected())?;
        appkit::post_wake();
        rx.recv().map_err(|_| disconnected())?
    }

    fn call<T: Send + 'static>(
        &self,
        task: impl FnOnce(&mut Windows) -> Result<T, OverlayError> + Send + 'static,
    ) -> Result<T, OverlayError> {
        Self::dispatch(&self.sender, move |state| {
            task(state.as_mut().ok_or_else(disconnected)?)
        })
    }
}

#[cfg(target_os = "macos")]
impl Drop for Panels {
    fn drop(&mut self) {
        let _ = self.sender.send(Box::new(|windows| {
            windows.take();
        }));
        appkit::post_wake();
    }
}

#[cfg(target_os = "macos")]
impl Surfaces for Panels {
    fn poll_interval(&self) -> Option<Duration> {
        None
    }
    fn waker(&self) -> Option<Wake> {
        let signal = self.signal.clone();
        Some(Arc::new(move || signal.notify()))
    }
    fn wait(&mut self, timeout: Option<Duration>) -> Result<(), OverlayError> {
        self.signal.wait(timeout);
        Ok(())
    }
    fn set_wake(&mut self, wake: Wake) {
        let _ = self.call(move |w| {
            w.wake = Some(wake);
            Ok(())
        });
    }
    fn take_canvas_reset(&mut self) -> bool {
        std::mem::take(&mut self.canvas_reset)
    }
    fn editor_draft(&mut self, draft: &str, marked: Option<&ImeEdit>) {
        draft.clone_into(&mut self.draft);
        self.marked = marked.cloned();
        let caret = self.caret.min(draft.len());
        let (marked, selected) = marked.map_or((0..0, caret..caret), |e| marked_ranges(draft, e));
        render::EDITOR_RANGES.set(Some(render::EditorRanges { marked, selected }));
        render::CANDIDATE.set(None);
    }
    fn supports_partial_canvas_updates(&self) -> bool {
        true
    }
    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
        if self.displays.borrow().is_empty() {
            self.workspace()?;
        }
        Ok(self
            .displays
            .borrow()
            .iter()
            .map(|display| {
                let mut info = display.screen.info();
                info.work_area = Some(display.usable);
                info.scale_factor = display.scale;
                info
            })
            .collect())
    }

    fn draw_update(&mut self, u: DrawUpdate<'_>) -> ResultOf<()> {
        if self.displays.borrow().is_empty() {
            self.workspace()?;
        }
        let displays = self.displays.borrow();
        let dock = displays
            .iter()
            .find(|d| d.screen.id.to_string() == u.dock_id || u.dock_id.is_empty())
            .copied()
            .ok_or_else(|| OverlayError::Unavailable("NSScreenNumber".into()))?;
        let screens: Vec<_> = displays.iter().map(|d| d.screen).collect();
        let layout = (u.workspace, screens.iter().map(Screen::info).collect());
        let rebuild = self.layout.as_ref() != Some(&layout);
        if rebuild && u.canvas.is_none() {
            self.canvas_reset = true;
        }
        let mut patches = Vec::new();
        if let Some(canvas) = u.canvas {
            let full = Rect {
                x: 0,
                y: 0,
                width: canvas.width(),
                height: canvas.height(),
            };
            if let Some(damage) = u.damage
                && !rebuild
            {
                for &area in damage {
                    if let Some((r, _)) = viewport::clamp_viewport(area, full) {
                        let patch = tiny_skia::IntRect::from_xywh(r.x, r.y, r.width, r.height)
                            .and_then(|b| canvas.clone_rect(b))
                            .ok_or_else(|| OverlayError::Backend("Canvas damage bounds".into()))?;
                        patches.push((r, patch));
                    }
                }
            } else {
                patches.push((full, canvas.clone()));
            }
        }
        let uploaded = !patches.is_empty();
        let frame = Frame {
            screens,
            dock,
            pill_input: u.pill_input,
            panel_input: u.panel_input,
            face: u.face,
            workspace: u.workspace,
            rebuild,
            patches,
            pill: u.pill.clone(),
            pill_bounds: u.pill_bounds,
            pill_dirty: u.pill_dirty,
            candidate: render::CANDIDATE.take(),
            panel: u.panel.map(|(p, b)| (p.clone(), b)),
            panel_dirty: u.panel_dirty,
        };
        self.call(move |w| w.draw(frame))?;
        if uploaded {
            self.layout = Some(layout);
            self.canvas_reset = false;
        }
        Ok(())
    }

    fn capture_excluded(&self) -> Result<bool, OverlayError> {
        self.call(|windows| Ok(windows.excluded))
    }

    fn confirm_pill_visible(&mut self) -> ResultOf<()> {
        self.call(Windows::confirm_pill_visible)
    }

    fn workspace(&self) -> Result<Rect, OverlayError> {
        let displays = self.call(|_| {
            screens()
                .map_err(|e| OverlayError::Backend(e.to_string()))?
                .into_iter()
                .map(appkit::Display::new)
                .collect::<ResultOf<Vec<_>>>()
        })?;
        let bounds = CoordinateMapper::new(displays.iter().map(|d| d.screen.info()).collect())
            .and_then(|m| m.bounds(None))
            .map_err(|e| OverlayError::Backend(e.to_string()))?;
        *self.displays.borrow_mut() = displays;
        Ok(bounds)
    }

    fn supports_transient_canvas(&self) -> bool {
        true
    }
    fn pointer_position(&self) -> Result<Option<(i32, i32)>, OverlayError> {
        crate::desktop::macos::hud_pointer().map_err(|e| OverlayError::Backend(e.to_string()))
    }

    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> Result<(), OverlayError> {
        self.draw_update(DrawUpdate {
            canvas,
            pill,
            workspace,
            pill_bounds,
            panel: None,
            panel_dirty: false,
            pill_dirty: true,
            pill_damage: None,
            damage: None,
            dock_id: "",
            face: super::FaceKind::Pill,
            pill_input: None,
            panel_input: None,
        })
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        let cleared = self.draft.is_empty() && self.marked.is_none();
        self.call(move |windows| {
            if visible && cleared {
                windows.discard_suspended_input();
            }
            windows.set_visible(visible)
        })
    }

    fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        let draft = self.draft.clone();
        let marked = self.marked.clone();
        self.call(move |windows| windows.set_editing(editing, draft, marked))
    }

    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        let (events, caret) = self.call(|windows| Ok(windows.poll()))?;
        self.caret = caret;
        Ok(events)
    }
}

// The bitmap can be cropped at the display work area. AppKit window points
// run bottom-up, while the renderer measures from the top-left in pixels.
pub(super) fn candidate_rect(
    (x, y, width, height): (i32, i32, u32, u32),
    (dx, dy): (i32, i32),
    window_height: f64,
    scale: f64,
) -> (f64, f64, f64, f64) {
    (
        f64::from(x - dx) / scale,
        window_height - (f64::from(y - dy) + f64::from(height)) / scale,
        f64::from(width) / scale,
        f64::from(height) / scale,
    )
}

// AppKit indexes NSString in UTF-16 code units. The HUD edits UTF-8 byte ranges.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TextRange {
    pub location: usize,
    pub length: usize,
}

impl TextRange {
    pub const NONE: Self = Self {
        location: isize::MAX as usize, // NSNotFound
        length: 0,
    };

    fn bytes(self, text: &str) -> Option<Range<usize>> {
        fn boundary(text: &str, mut units: usize) -> Option<usize> {
            for (byte, ch) in text.char_indices() {
                if units == 0 {
                    return Some(byte);
                }
                units = units.checked_sub(ch.len_utf16())?;
            }
            (units == 0).then_some(text.len())
        }
        let start = boundary(text, self.location)?;
        let end = start + boundary(&text[start..], self.length)?;
        Some(start..end)
    }

    fn utf16(text: &str, bytes: Range<usize>) -> Self {
        Self {
            location: text[..bytes.start].encode_utf16().count(),
            length: text[bytes].encode_utf16().count(),
        }
    }
}

// Matches the event codes in input.m.
pub(super) const MARK: u32 = 1;
pub(super) const INSERT: u32 = 2;
pub(super) const UNMARK: u32 = 3;
pub(super) const CANCEL: u32 = 4;
pub(super) const DELETE: u32 = 5;
pub(super) const ENTER: u32 = 6;

fn marked_ranges(draft: &str, edit: &ImeEdit) -> (Range<usize>, Range<usize>) {
    let start = edit.replacement.as_ref().map_or(draft.len(), |r| r.start);
    let end = start + edit.text.len();
    let selected = edit
        .selected
        .as_ref()
        .map_or(end..end, |r| start + r.start..start + r.end);
    (start..end, selected)
}

// The HUD suppresses Enter in the batch that commits a candidate. The view
// already consumes Return on that key, so a queued Enter is a distinct press.
pub(super) fn take_inputs(events: &mut Vec<UiInput>) -> Vec<UiInput> {
    let mut committed = false;
    let split = events.iter().position(|input| {
        committed |= matches!(input, UiInput::CommitText(_));
        committed && matches!(input, UiInput::Enter)
    });
    let mut batch = std::mem::take(events);
    if let Some(index) = split {
        *events = batch.split_off(index);
    }
    batch
}

// The input method can query the document again before the worker polls.
// Mirror edits synchronously on the AppKit thread, never in the shared scene.
#[derive(Default)]
pub(super) struct Editor {
    draft: String,
    marked: Option<ImeEdit>,
    pub caret: usize,
    active: bool,
    pub events: Vec<UiInput>,
}

impl Editor {
    pub fn focus(&mut self, draft: String, marked: Option<ImeEdit>) {
        if self.draft != draft || self.marked != marked {
            self.caret = draft.len();
            self.draft = draft;
            self.marked = marked;
        }
        self.active = true;
    }

    pub fn blur(&mut self, temporary: bool) {
        self.active = false;
        self.events.clear();
        if !temporary {
            *self = Self::default();
        }
    }

    pub fn document(&self) -> (String, TextRange, TextRange) {
        let mut text = self.draft.clone();
        let Some(edit) = &self.marked else {
            let selection = TextRange::utf16(&text, self.caret..self.caret);
            return (text, TextRange::NONE, selection);
        };
        let (marked, selection) = marked_ranges(&text, edit);
        text.replace_range(
            edit.replacement.clone().unwrap_or(text.len()..text.len()),
            &edit.text,
        );
        let marked = TextRange::utf16(&text, marked);
        let selection = TextRange::utf16(&text, selection);
        (text, marked, selection)
    }

    // setMarkedText's selection is relative to the incoming string. An explicit
    // update within an existing mark edits that mark, retaining its draft target.
    fn edit(
        &self,
        value: &str,
        selected: TextRange,
        replacement: TextRange,
        commit: bool,
    ) -> Option<ImeEdit> {
        if value
            .chars()
            .any(|c| c.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&c))
        {
            return None;
        }
        let mut selection = if selected == TextRange::NONE {
            None
        } else {
            Some(selected.bytes(value)?)
        };
        let mut text = value.to_owned();
        let mut target = self
            .marked
            .as_ref()
            .and_then(|edit| edit.replacement.clone())
            .or_else(|| (self.caret != self.draft.len()).then_some(self.caret..self.caret));
        if replacement != TextRange::NONE {
            if let Some(previous) = &self.marked {
                let part = if commit {
                    // insertText indexes the visible document. Fold the mark
                    // and any adjacent replacement into one edit of the draft.
                    let original = target.clone().unwrap_or(self.caret..self.caret);
                    let mut visible = self.draft.clone();
                    visible.replace_range(original.clone(), &previous.text);
                    let r = replacement.bytes(&visible)?;
                    let start = original.start.min(r.start);
                    let end = (original.start + previous.text.len()).max(r.end);
                    let replaced = start..end - previous.text.len() + original.len();
                    if replaced != original {
                        target = Some(replaced);
                    }
                    text = visible[start..end].to_owned();
                    r.start - start..r.end - start
                } else {
                    text = previous.text.clone();
                    replacement.bytes(&text)?
                };
                let at = part.start;
                text.replace_range(part, value);
                selection = Some(selection.map_or(at + value.len()..at + value.len(), |r| {
                    at + r.start..at + r.end
                }));
            } else {
                target = Some(replacement.bytes(&self.draft)?);
            }
        }
        Some(ImeEdit {
            text,
            selected: selection,
            replacement: target,
        })
    }

    pub fn input(&mut self, kind: u32, value: &str, selected: TextRange, replacement: TextRange) {
        if !self.active {
            return;
        }
        let event = match kind {
            MARK | INSERT => {
                let Some(edit) = self.edit(value, selected, replacement, kind == INSERT) else {
                    return;
                };
                if kind == MARK && !edit.text.is_empty() {
                    self.marked = Some(edit.clone());
                    UiInput::Preedit(edit)
                } else if kind == MARK || (edit.text.is_empty() && self.marked.is_some()) {
                    self.marked = None;
                    UiInput::CancelComposition
                } else if self.marked.is_none() && edit.replacement.is_none() {
                    self.draft.push_str(&edit.text);
                    self.caret = self.draft.len();
                    UiInput::Text(edit.text)
                } else {
                    self.commit(edit)
                }
            }
            UNMARK => {
                let Some(edit) = self.marked.take() else {
                    return;
                };
                self.commit(edit)
            }
            CANCEL if self.marked.take().is_some() => UiInput::CancelComposition,
            CANCEL => UiInput::Escape,
            DELETE if self.marked.is_none() && self.caret > 0 => {
                let (start, _) = self.draft[..self.caret].char_indices().next_back().unwrap();
                if self.caret == self.draft.len() {
                    self.draft.pop();
                    self.caret = start;
                    UiInput::Backspace
                } else {
                    self.commit(ImeEdit {
                        text: String::new(),
                        selected: None,
                        replacement: Some(start..self.caret),
                    })
                }
            }
            ENTER if self.marked.is_none() && !self.draft.trim().is_empty() => UiInput::Enter,
            _ => return,
        };
        self.events.push(event);
    }

    fn commit(&mut self, edit: ImeEdit) -> UiInput {
        let end = self.draft.len();
        let r = edit.replacement.clone().unwrap_or(end..end);
        self.caret = r.start + edit.selected.as_ref().map_or(edit.text.len(), |s| s.end);
        self.draft.replace_range(r, &edit.text);
        self.marked = None;
        UiInput::CommitText(edit)
    }
}
