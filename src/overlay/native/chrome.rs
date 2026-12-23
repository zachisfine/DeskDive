use super::*;
use crate::i18n::MsgKey;
use companion::{CompanionSurface, Helmet, Motion, SkinCatalog, SkinLoadOutcome, SkinWorker};

impl HudContext {
    pub(in crate::overlay) fn allows_sharing(&self, state: &PillState) -> bool {
        self.presentation == HudPresentation::None
            && !matches!(
                state,
                PillState::Paused | PillState::Terminated | PillState::Reviewing(_)
            )
    }
}

struct Drag {
    start: (i32, i32),
    grab: (i32, i32),
    host: Rect,
    scale: f32,
    // Set on the first threshold crossing, even if the pointer later returns.
    position: Option<(i32, i32)>,
}

#[derive(Default)]
pub(in crate::overlay) struct Chrome {
    pub compact: bool,
    pub sharing: bool,
    visible: bool,
    pub tray: TrayAvailability,
    pub open: bool,
    pub model: QuickPanel,
    pub view: Option<panel::PanelView>,
    pub panel_gen: u64,
    panel: panel::Popover,
    hover_changed: bool,
    pub motion: Motion,
    helmet: Helmet,
    loader: Option<SkinWorker>,
    pub skin: Option<SkinCatalog>,
    available: Vec<SkinId>,
    drag: Option<Drag>,
    pill_docked: bool,
}

impl Chrome {
    pub(super) fn start_loader(
        &mut self,
        tx: std::sync::Weak<mpsc::Sender<Request>>,
        id: SkinId,
        waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) {
        if let Some(root) = crate::config::default_config_dir() {
            self.loader = SkinWorker::with_wake(root, move || {
                if let Some(tx) = tx.upgrade() {
                    let _ = tx.send((Command::SkinReady, Box::new(|_| {})));
                    if let Some(waker) = &waker {
                        waker();
                    }
                }
            })
            .ok();
            if id != SkinId::default() {
                self.select(id);
            }
        }
    }

    pub fn select(&mut self, id: SkinId) {
        if self.loader.is_none()
            && let Some(path) = crate::config::default_config_dir()
        {
            self.loader = SkinWorker::new(path).ok();
        }
        self.skin = None;
        self.panel.skin_notice = self.loader.is_none().then_some(MsgKey::SkinDiscoveryFailed);
        if let Some(worker) = &mut self.loader {
            worker.request(id);
        }
        self.invalidate();
    }

    pub fn loaded(&mut self) -> bool {
        let Some(update) = self.loader.as_mut().and_then(SkinWorker::try_recv) else {
            return false;
        };
        self.panel.skin_notice = if update.discovery_failed {
            Some(MsgKey::SkinDiscoveryFailed)
        } else if update.outcome == SkinLoadOutcome::Fallback {
            Some(MsgKey::SkinUnavailable)
        } else {
            None
        };
        self.skin = Some(update.catalog);
        self.available = update.available;
        self.invalidate();
        true
    }

    pub fn invalidate(&mut self) {
        if self.view.is_some() || self.open {
            self.panel_gen = self.panel_gen.wrapping_add(1);
        }
        self.view = None;
    }

    pub(super) fn panel_status(
        &mut self,
        cause: Option<crate::control::PauseCause>,
        sharing: bool,
    ) -> bool {
        if self.panel.pause_cause == cause && self.panel.sharing_annotations == sharing {
            return false;
        }
        if cause.is_some() && self.panel.pause_cause != cause {
            self.panel.reset();
        }
        self.panel.pause_cause = cause;
        self.panel.sharing_annotations = sharing;
        self.invalidate();
        self.open
    }

    pub fn close(&mut self) {
        if self.open || self.view.is_some() {
            self.invalidate();
            self.open = false;
            self.panel.reset();
        }
    }

    pub fn toggle(&mut self, skin: &SkinId) {
        self.cancel_drag();
        if self.open {
            self.close();
            return;
        }
        self.open = true;
        if self.visible
            && self.skin.is_none()
            && let Some(worker) = &mut self.loader
        {
            worker.request(skin.clone());
        }
        self.invalidate();
    }

    pub fn panel_click(&mut self, x: i32, y: i32) -> Option<PanelAction> {
        let (changed, action) = self.panel.click(self.view.as_ref()?, x, y);
        self.drag = None;
        if matches!(
            action,
            Some(
                PanelAction::SetMode(_)
                    | PanelAction::SetPacing(_)
                    | PanelAction::SetLocale(_)
                    | PanelAction::SelectSkin(_)
            ) | None
        ) {
            if changed {
                self.invalidate();
            }
        } else {
            self.close();
        }
        action
    }

    pub fn panel_hover(&mut self, point: Option<(i32, i32)>) -> bool {
        if self
            .view
            .as_ref()
            .is_some_and(|view| self.panel.hover(view, point))
        {
            // Only the tint changes. A press from the same native batch still
            // refers to these hit rectangles.
            self.hover_changed = true;
            self.panel_gen = self.panel_gen.wrapping_add(1);
            true
        } else {
            false
        }
    }

    pub fn panel_scroll(&mut self, rows: i32) -> bool {
        let changed = self
            .view
            .as_ref()
            .is_some_and(|view| self.panel.scroll(view, rows));
        if changed {
            self.invalidate();
        }
        changed
    }

    pub fn panel_drag(&mut self, _x: i32, y: i32, end: bool) -> bool {
        let changed = self.panel.drag(y, end);
        if changed {
            self.invalidate();
        }
        changed
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn drag_position(&self) -> Option<(i32, i32)> {
        self.drag.as_ref().and_then(|d| d.position)
    }

    pub fn cancel_drag(&mut self) {
        self.drag = None;
        self.panel.cancel_drag();
    }

    pub fn place_pill(&self, layout: &mut PillLayout, options: &HudOptions) {
        if layout.card.is_none() {
            layout.place_pill(
                options.top_offset,
                self.pill_docked.then_some(options.anchor),
                self.drag_position(),
            );
        }
    }

    pub fn allows_panel(state: &PillState, presentation: &HudPresentation) -> bool {
        !matches!(
            state,
            PillState::Reviewing(_) | PillState::Editing | PillState::Terminated
        ) && !matches!(presentation, HudPresentation::Trusted(_))
    }

    pub fn resolved_style(&self, style: HudStyle) -> HudStyle {
        // A hidden tray or tucked helmet cannot convey a persistent indicator.
        if self.sharing || self.model.recording.is_active() {
            return HudStyle::Pill;
        }
        self.tray.resolved_style(style, self.panel.last_visible)
    }

    pub fn uses_companion(
        &self,
        state: &PillState,
        presentation: &HudPresentation,
        live: bool,
        options: &HudOptions,
    ) -> bool {
        live && self.resolved_style(options.style) != HudStyle::Pill
            && Self::allows_panel(state, presentation)
    }

    pub fn remember_style(&mut self, style: HudStyle) {
        if style != HudStyle::TrayOnly {
            self.panel.last_visible = style;
        }
    }

    pub fn configure(
        &mut self,
        state: &PillState,
        presentation: &HudPresentation,
        live: bool,
        options: &HudOptions,
        layout: &mut PillLayout,
    ) {
        self.remember_style(options.style);
        layout.sharing = self.sharing;
        layout.update_recording(&self.model.recording);
        if self.sharing || layout.recording.is_some() {
            layout.reserve_recording(state);
        }
        let compact = self.uses_companion(state, presentation, live, options);
        let visible = compact && self.resolved_style(options.style) == HudStyle::Companion;
        if self.compact != compact || self.visible != visible {
            self.cancel_drag();
        }
        self.compact = compact;
        self.visible = visible;
        if !Self::allows_panel(state, presentation) {
            self.cancel_drag();
            self.close();
        }
        if !self.visible {
            self.motion = Motion::default();
        }
        if self.compact {
            layout.stop = None;
            layout.resume = None;
            layout.editor = None;
        } else {
            self.place_pill(layout, options);
        }
    }
    pub fn input(&self, layout: &PillLayout) -> Option<Rect> {
        if !self.compact {
            return Some(Rect {
                x: 0,
                y: 0,
                ..layout.bounds
            });
        }
        self.visible.then_some(layout.orb)
    }
    pub fn hover(&mut self, layout: &PillLayout, point: Option<(i32, i32)>) -> bool {
        if !self.visible {
            return false;
        }
        let inside = point.is_some_and(|point| {
            let (x, y) = layout.local_point(point);
            layout.orb.contains(x, y)
        });
        let changed = self.motion.hovered != inside;
        self.motion.hovered = inside;
        changed
    }
    /// Called only after the displayed controls and any prior Stop have had priority.
    pub fn body_press(
        &mut self,
        layout: &PillLayout,
        local: (i32, i32),
        press: Option<(i32, i32)>,
        skin: &SkinId,
    ) {
        let inside = if self.compact {
            self.visible && layout.orb.contains(local.0, local.1)
        } else {
            layout.contains(local.0, local.1)
        };
        if !inside {
            return;
        }
        if let Some(start) = press {
            self.hover(layout, Some(start));
            self.drag = Some(Drag {
                start,
                grab: local,
                host: layout.host,
                scale: layout.scale,
                position: None,
            });
        } else if !self.dragging() {
            self.toggle(skin);
        }
    }

    pub fn pointer(&mut self, input: &UiInput, options: &mut HudOptions) -> Option<HudAnchor> {
        use HudAnchor::*;
        let (UiInput::Motion(x, y) | UiInput::Release(x, y)) = *input else {
            return None;
        };
        let drag = self.drag.as_mut()?;
        let distance = (x.abs_diff(drag.start.0) as f32).hypot(y.abs_diff(drag.start.1) as f32);
        if drag.position.is_some() || distance > 5. * drag.scale {
            drag.position = Some((x.saturating_sub(drag.grab.0), y.saturating_sub(drag.grab.1)));
        }
        let h = drag.host;
        let moved = drag.position.is_some();
        if moved {
            self.close();
        }
        if !matches!(input, UiInput::Release(..)) {
            return None;
        }
        self.drag = None;
        if !moved {
            self.toggle(&options.skin);
            return None;
        }
        self.pill_docked |= !self.compact;
        let left = x < h.x.saturating_add_unsigned(h.width / 2);
        let anchors = if left {
            [TopLeft, MiddleLeft, BottomLeft]
        } else {
            [TopRight, MiddleRight, BottomRight]
        };
        let row = (i64::from(y) - i64::from(h.y)) * 3 / i64::from(h.height.max(1));
        options.anchor = anchors[row.clamp(0, 2) as usize];
        Some(options.anchor)
    }

    pub fn ensure_panel_view(
        &mut self,
        layout: &PillLayout,
        options: &HudOptions,
        pill: &PillState,
        fonts: &mut cosmic_text::FontSystem,
    ) -> ResultOf<()> {
        if !self.open || (self.view.is_some() && !self.hover_changed) {
            return Ok(());
        }
        self.hover_changed = false;
        let mut model = self.model.clone();
        use crate::control::SessionState;
        // Keep the action strip and pause reason on the same frame, even
        // when the tray's copy of the session state arrives later.
        model.session_state = Some(match pill {
            PillState::Ready => SessionState::Ready,
            PillState::Listening => SessionState::Listening,
            PillState::Running => SessionState::Running,
            PillState::Paused => SessionState::Paused,
            PillState::Reviewing(_) => SessionState::Reviewing,
            PillState::Editing => SessionState::Editing,
            PillState::Terminated => SessionState::Terminated,
        });
        model.settings.locale = options.locale;
        model.settings.hud_style = options.style;
        model.settings.hud_anchor = options.anchor;
        model.settings.skin = options.skin.clone();
        if model.available_skins.is_empty() {
            model.available_skins.clone_from(&self.available);
        }
        let anchor = if self.compact {
            companion::CompanionGeometry::docked(layout.host, options.anchor, layout.scale, 0.)
                .sprite_bounds
        } else {
            layout.bounds
        };
        self.view = Some(self.panel.render(
            &model,
            self.resolved_style(options.style),
            anchor,
            layout.host,
            layout.scale,
            fonts,
        )?);
        Ok(())
    }

    pub fn draw(
        &mut self,
        layout: &mut PillLayout,
        options: &HudOptions,
        pill: &PillState,
        animation: &Animation,
        now: Instant,
        fonts: &mut cosmic_text::FontSystem,
    ) -> ResultOf<Pixmap> {
        if !self.visible {
            layout.bounds = Rect {
                x: layout.host.x,
                y: layout.host.y,
                width: 1,
                height: 1,
            };
            layout.orb = Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            };
            self.ensure_panel_view(layout, options, pill, fonts)?;
            return Ok(Pixmap::new(1, 1).unwrap());
        }
        let state = companion::expression(
            pill,
            animation.phase(),
            !animation.partial.is_empty(),
            self.motion.done,
            now,
        );
        let paused = *pill == PillState::Paused;
        self.motion
            .update(now, state, self.open, paused, self.skin.as_ref());
        let surface =
            CompanionSurface::docked(layout.host, options, layout.scale, &self.motion, now);
        let g = surface.geometry();
        layout.bounds = g.surface_bounds;
        layout.orb = g.local(g.interactive_region);
        self.ensure_panel_view(layout, options, pill, fonts)?;
        let t = now
            .saturating_duration_since(self.motion.since.unwrap())
            .as_secs_f32();
        Ok(surface.render(
            &mut self.helmet,
            layout.host,
            self.skin.as_ref(),
            t,
            animation.direction(g.sprite_bounds),
            paused,
        ))
    }
}
