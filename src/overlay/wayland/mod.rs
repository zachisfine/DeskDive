mod display;
pub mod layer_shell;
mod output;
mod pointer;
mod shm;
mod surface;
#[cfg(test)]
mod tests;

use super::{
    FaceKind, InputShape, OverlayError, ResultOf,
    native::{DrawUpdate, Surfaces, UiInput},
};
use crate::desktop::Rect;
use display::Display;
use output::Screen;
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::Arc,
    time::{Duration, Instant},
};
use surface::{Plane, Role, Shell};
use tiny_skia::Pixmap;
use wayland_client::Connection;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;

const TIMEOUT: Duration = Duration::from_secs(2);

fn backend(e: impl std::fmt::Display) -> OverlayError {
    OverlayError::Backend(format!("Wayland HUD: {e}"))
}

pub(crate) fn has_layer_shell() -> Option<bool> {
    let display = Display::open(
        Connection::connect_to_env().ok()?,
        Duration::from_millis(300),
    )
    .ok()?;
    Some(display.has_layer_shell())
}

pub(in crate::overlay) struct Windows {
    canvases: Vec<Plane>,
    face: Option<Plane>,
    panel: Option<Plane>,
    visible: bool,
    canvas_reset: bool,
    shell: Shell,
    display: Display,
    xdg: Option<ZxdgOutputManagerV1>,
    screens: Vec<Screen>,
    usable: Option<(String, Rect)>,
    relayout: bool,
    receiver: UnixStream,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        Self::from_connection(
            wayland_client::Connection::connect_to_env()
                .map_err(|e| OverlayError::Unavailable(e.to_string()))?,
        )
    }

    fn from_connection(connection: Connection) -> Result<Self, OverlayError> {
        let mut display = Display::open(connection, TIMEOUT)?;
        let shell = Shell::bind(&display)?;
        let _seat = display.bind::<wayland_client::protocol::wl_seat::WlSeat>();
        let xdg = display.bind();
        let screens = display.screens(xdg.as_ref())?;
        let (receiver, sender) = UnixStream::pair().map_err(backend)?;
        receiver.set_nonblocking(true).map_err(backend)?;
        sender.set_nonblocking(true).map_err(backend)?;
        let wake = Arc::new(move || {
            let _ = (&sender).write(&[1]);
        });
        Ok(Self {
            display,
            xdg,
            screens,
            usable: None,
            relayout: false,
            receiver,
            wake,
            shell,
            canvases: Vec::new(),
            face: None,
            panel: None,
            visible: false,
            canvas_reset: false,
        })
    }

    fn present(&mut self) -> ResultOf<bool> {
        if self.visible
            && let Some((id, area)) = self
                .face
                .as_ref()
                .or(self.panel.as_ref())
                .and_then(Plane::usable_size)
        {
            let previous = self
                .usable
                .as_ref()
                .filter(|(old, _)| *old == id)
                .map(|(_, r)| *r);
            if previous != Some(area) {
                self.relayout |= self
                    .screens
                    .iter()
                    .any(|s| s.id == id && previous.unwrap_or(s.bounds) != area);
                self.usable = Some((id, area));
            }
        }
        // The shadow lives on the Canvas. Do not upload it ahead of the
        // corresponding Pill while the compositor configures a new layout.
        let mut mapped = true;
        for plane in self
            .canvases
            .iter_mut()
            .chain(&mut self.face)
            .chain(&mut self.panel)
        {
            if self.visible {
                mapped &= plane.prepare(
                    &self.shell,
                    self.usable.as_ref().map(|(_, r)| *r),
                    &mut self.display.state.pointer,
                );
            } else {
                plane.hide();
            }
        }
        if self.visible {
            for plane in self
                .canvases
                .iter_mut()
                .chain(&mut self.face)
                .chain(&mut self.panel)
            {
                plane.show(&self.shell, mapped)?;
                mapped &= plane.mapped();
            }
        }
        self.display.conn.flush().map_err(backend)?;
        Ok(mapped)
    }

    fn sync_layers(&mut self, wait_for_pill: bool) -> ResultOf<()> {
        let deadline = Instant::now() + TIMEOUT;
        while !self.present()?
            || (wait_for_pill && !self.face.as_ref().is_some_and(Plane::frame_ready))
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || self.display.state.closed {
                return Err(OverlayError::Unavailable(
                    "Wayland layer did not map".into(),
                ));
            }
            self.display.read(-1, Some(remaining))?;
            self.display
                .queue
                .dispatch_pending(&mut self.display.state)
                .map_err(backend)?;
        }
        self.display.sync(TIMEOUT)?;
        if wait_for_pill && (self.display.state.closed || self.display.state.outputs_changed) {
            return Err(OverlayError::Unavailable("Wayland layer changed".into()));
        }
        Ok(())
    }

    fn stage_canvas(
        &mut self,
        image: &Pixmap,
        workspace: Rect,
        damage: Option<&[Rect]>,
    ) -> ResultOf<()> {
        if self.canvases.is_empty() {
            for screen in &self.screens {
                self.canvases.push(Plane::new(
                    &self.shell,
                    screen,
                    Role::Canvas,
                    screen.bounds,
                )?);
            }
        }
        for (plane, screen) in self.canvases.iter_mut().zip(&self.screens) {
            plane.update(&self.shell, image, workspace, screen.bounds, damage)?;
        }
        self.canvas_reset = false;
        Ok(())
    }

    fn change_outputs(&mut self, screens: Vec<Screen>) {
        // The renderer retains the Canvas when only the display scale or
        // identity changed. Keep its pixels across the new configure cycle.
        if self
            .screens
            .iter()
            .map(|s| s.bounds)
            .eq(screens.iter().map(|s| s.bounds))
        {
            for (canvas, screen) in self.canvases.iter_mut().zip(&screens) {
                canvas.rebind(screen);
            }
        } else {
            self.canvases.clear();
            self.canvas_reset = true;
        }
        // A removed wl_output invalidates its role and every pointer ID.
        // The next layout resolves the saved monitor (or its fallback).
        self.face = None;
        self.panel = None;
        self.display.state.closed = false;
        self.screens = screens;
        self.usable = None;
    }
}

impl Surfaces for Windows {
    fn poll_interval(&self) -> Option<Duration> {
        None
    }

    fn waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        Some(self.wake.clone())
    }

    fn take_canvas_reset(&mut self) -> bool {
        std::mem::take(&mut self.canvas_reset)
    }

    fn wait(&mut self, timeout: Option<Duration>) -> ResultOf<()> {
        if !self.relayout
            && !self.display.state.outputs_changed
            && !self.display.state.closed
            && self.display.state.pointer.pending.is_empty()
        {
            self.display.read(self.receiver.as_raw_fd(), timeout)?;
        }
        let _ = self.receiver.read(&mut [0; 1024]);
        Ok(())
    }
    fn supports_confirmation(&self) -> bool {
        false
    }

    fn workspace(&self) -> Result<Rect, OverlayError> {
        crate::desktop::CoordinateMapper::new(self.displays()?)
            .and_then(|map| map.bounds(None))
            .map_err(backend)
    }

    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
        Ok(self
            .screens
            .iter()
            .enumerate()
            .map(|(index, screen)| crate::desktop::MonitorInfo {
                id: screen.id.clone(),
                bounds: screen.bounds,
                scale_factor: screen.scale,
                primary: index == 0,
                work_area: self
                    .usable
                    .as_ref()
                    .filter(|(id, _)| *id == screen.id)
                    .map(|(_, r)| *r),
            })
            .collect())
    }
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> Result<(), OverlayError> {
        let dock = self
            .screens
            .first()
            .ok_or_else(|| backend("wl_output"))?
            .id
            .clone();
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
            dock_id: &dock,
            face: FaceKind::Pill,
            pill_input: None,
            panel_input: None,
        })
    }

    fn draw_update(&mut self, update: DrawUpdate<'_>) -> ResultOf<()> {
        if let Some(image) = update.canvas {
            self.stage_canvas(image, update.workspace, update.damage)?;
        }
        let screen = self
            .screens
            .iter()
            .find(|s| s.id == update.dock_id)
            .ok_or_else(|| backend("wl_output"))?;
        if self.usable.as_ref().is_some_and(|(id, _)| *id != screen.id) {
            self.usable = None;
        }
        let (role, mask) = match update.face {
            FaceKind::Companion => (Role::Companion, update.pill_input),
            FaceKind::Pill => (Role::Pill, update.pill_input),
            // Layer shell has no attested source for approval.
            FaceKind::Trusted => (Role::Pill, None),
        };
        if role == Role::Companion && mask.is_none() {
            // Tray-only has no chrome: even a transparent 1px stand-in is
            // invalid with set_buffer_scale(2) and no viewporter.
            self.face = None;
        } else {
            Plane::stage(
                &mut self.face,
                &self.shell,
                screen,
                role,
                (update.pill, update.pill_bounds, update.pill_damage),
                mask,
                update.pill_dirty,
            )?;
        }
        if let Some((image, bounds)) = update.panel {
            Plane::stage(
                &mut self.panel,
                &self.shell,
                screen,
                Role::Panel,
                (image, bounds, None),
                update.panel_input,
                update.panel_dirty,
            )?;
        } else {
            self.panel = None;
        }
        let pending_layout = self.visible
            && (update.panel_dirty
                || self
                    .face
                    .iter()
                    .chain(&self.panel)
                    .any(Plane::layout_pending));
        if !self.present()? && pending_layout {
            // Never acknowledge new controls while their buffer is waiting
            // for configure or release. Animation-only updates stay paced.
            self.set_visible(true)?;
        }
        Ok(())
    }

    fn supports_partial_canvas_updates(&self) -> bool {
        true
    }

    fn supports_transient_canvas(&self) -> bool {
        true
    }

    fn confirm_pill_visible(&mut self) -> ResultOf<()> {
        if !self.visible || self.face.is_none() {
            return Err(OverlayError::sharing_unavailable());
        }
        // A same-size change can still be waiting for a free wl_shm slot.
        // Wait for the frame callback on the committed Pill buffer too.
        self.sync_layers(true)
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        self.visible = visible;
        self.sync_layers(false)
    }

    fn set_editing(&mut self, _editing: bool) -> Result<(), OverlayError> {
        Ok(())
    }

    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        self.display.read(-1, Some(Duration::ZERO))?;
        self.display
            .queue
            .dispatch_pending(&mut self.display.state)
            .map_err(backend)?;
        // Translate against the surfaces visible at dispatch. A replacement
        // invalidates their hits, but an already pressed Stop must still stop.
        let mut inputs = Vec::new();
        for (id, pos, action) in std::mem::take(&mut self.display.state.pointer.pending) {
            if let Some(input) = self
                .face
                .iter()
                .chain(&self.panel)
                .find_map(|plane| plane.input(&id, pos, action))
            {
                // wl_pointer loses the implicit grab on leave or seat removal.
                if matches!(action, pointer::Action::Leave) {
                    inputs.push(UiInput::CancelDrag);
                }
                inputs.push(input);
            }
        }
        if self.display.state.outputs_changed {
            let screens = self.display.screens(self.xdg.as_ref())?;
            if self.screens != screens {
                self.change_outputs(screens);
                inputs.insert(0, UiInput::Redraw);
                return Ok(inputs);
            }
        }
        if self.display.state.closed {
            return Err(OverlayError::Unavailable(
                "Wayland compositor closed HUD".into(),
            ));
        }
        if self.visible {
            self.present()?;
        }
        if std::mem::take(&mut self.relayout) {
            inputs.insert(0, UiInput::Redraw);
        }
        Ok(inputs)
    }
}
