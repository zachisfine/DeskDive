use super::{
    InputShape, OverlayError, Rect, ResultOf, backend,
    display::{Display, State},
    layer_shell::{
        zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
    },
    output::Screen,
    pointer::{Action, Pointer, Position},
    shm::Buffers,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tiny_skia::{IntRect, Pixmap};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    protocol::{
        wl_callback, wl_compositor::WlCompositor, wl_display::WlDisplay, wl_region::WlRegion,
        wl_shm::WlShm, wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

pub(super) struct Shell {
    compositor: WlCompositor,
    shell: ZwlrLayerShellV1,
    shm: WlShm,
    viewporter: Option<WpViewporter>,
    kwin_display: Option<WlDisplay>,
    qh: QueueHandle<State>,
}

impl Shell {
    pub fn bind(display: &Display) -> ResultOf<Self> {
        let missing = |name| OverlayError::Unavailable(format!("compositor lacks {name}"));
        Ok(Self {
            shell: display
                .bind()
                .ok_or_else(|| missing("zwlr_layer_shell_v1"))?,
            compositor: display.bind().ok_or_else(|| missing("wl_compositor"))?,
            shm: display.bind().ok_or_else(|| missing("wl_shm"))?,
            viewporter: display.bind(),
            kwin_display: display
                .state
                .globals
                .iter()
                .any(|g| g.interface == "org_kde_plasma_shell")
                .then(|| display.conn.display()),
            qh: display.queue.handle(),
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Role {
    Canvas,
    Pill,
    Companion,
    Panel,
}

pub(super) struct Plane {
    role: Role,
    screen: Screen,
    bounds: Rect,
    buffers: Buffers,
    surface: Option<Surface>,
    previous: Option<Surface>,
    input: Option<InputShape>,
    dirty: bool,
}

impl Plane {
    pub fn new(shell: &Shell, screen: &Screen, role: Role, bounds: Rect) -> ResultOf<Self> {
        let buffers = Buffers::new(&shell.shm, &shell.qh, (bounds.width, bounds.height))?;
        Ok(Self {
            role,
            screen: screen.clone(),
            bounds,
            buffers,
            surface: None,
            previous: None,
            input: None,
            dirty: true,
        })
    }

    pub fn stage(
        plane: &mut Option<Self>,
        shell: &Shell,
        screen: &Screen,
        role: Role,
        (image, bounds, damage): (&Pixmap, Rect, Option<Rect>),
        input: Option<InputShape>,
        repaint: bool,
    ) -> ResultOf<()> {
        let replace = plane
            .as_ref()
            .is_none_or(|p| p.role != role || p.screen != *screen);
        if replace {
            *plane = Some(Self::new(shell, screen, role, bounds)?);
        }
        let p = plane.as_mut().unwrap();
        if repaint || replace || bounds != p.bounds {
            p.update(
                shell,
                image,
                bounds,
                bounds,
                damage.as_ref().map(std::slice::from_ref),
            )?;
        }
        p.input = input;
        Ok(())
    }

    pub fn usable_size(&self) -> Option<(String, Rect)> {
        let surface = self.surface.as_ref()?;
        // Only the all-edges probe measures the work area. Later configures
        // describe individual layers.
        if surface.placement.is_some() {
            return None;
        }
        let configure = surface.configure.lock().unwrap();
        configure.acked?;
        let (width, height) = configure.size;
        let b = self.screen.bounds;
        let (w, h) = self.screen.size;
        let scale = |length: u32, full: u32, physical: u32| {
            if length == 0 || length >= full {
                physical
            } else {
                (u64::from(length) * u64::from(physical) / u64::from(full)) as u32
            }
        };
        // Layer shell reports the available extent, but owns its origin.
        // Keep coordinates relative to that origin for zone-zero placement.
        Some((
            self.screen.id.clone(),
            Rect {
                width: scale(width, w, b.width),
                height: scale(height, h, b.height),
                ..b
            },
        ))
    }

    pub fn update(
        &mut self,
        shell: &Shell,
        image: &Pixmap,
        image_bounds: Rect,
        bounds: Rect,
        damage: Option<&[Rect]>,
    ) -> ResultOf<()> {
        let source = IntRect::from_xywh(
            bounds.x - image_bounds.x,
            bounds.y - image_bounds.y,
            bounds.width,
            bounds.height,
        )
        .filter(|r| {
            r.x() >= 0
                && r.y() >= 0
                && r.right() as u32 <= image.width()
                && r.bottom() as u32 <= image.height()
        })
        .ok_or_else(|| backend("HUD pixels do not cover the output"))?;
        if self.buffers.size != (bounds.width, bounds.height) {
            self.buffers = Buffers::new(&shell.shm, &shell.qh, (bounds.width, bounds.height))?;
        }
        let damage = damage.filter(|_| self.bounds == bounds);
        self.bounds = bounds;
        self.dirty |= self.buffers.paint(image, source, damage);
        Ok(())
    }

    pub fn hide(&mut self) {
        self.previous = None;
        if self.surface.take().is_some() {
            self.buffers.invalidate();
        }
        self.dirty = true;
    }

    pub fn rebind(&mut self, screen: &Screen) {
        self.hide();
        self.screen = screen.clone();
    }

    pub fn input(
        &self,
        id: &wayland_client::backend::ObjectId,
        pos: Position,
        action: Action,
    ) -> Option<super::UiInput> {
        let surface = self.surface.as_ref()?;
        if surface.wl.id() != *id {
            return None;
        }
        let mut pixels = pos.pixels.unwrap_or(surface.pixels?);
        let mut logical = surface.placement?.bounds;
        if self.role == Role::Pill && matches!(action, Action::Drag | Action::Release) {
            // A grab can span the output. Extrapolating the rounded viewport
            // scale across it would amplify a fractional-pixel rounding error.
            (pixels.width, pixels.height) = (self.screen.bounds.width, self.screen.bounds.height);
            (logical.width, logical.height) = self.screen.size;
        }
        super::pointer::translate(
            self.role,
            pixels,
            logical,
            surface.input?,
            pos.local,
            action,
        )
    }

    pub fn prepare(&mut self, shell: &Shell, usable: Option<Rect>, pointer: &mut Pointer) -> bool {
        let surface = self
            .surface
            .get_or_insert_with(|| Surface::new(shell, &self.screen, self.role, None));
        let configure = *surface.configure.lock().unwrap();
        if configure.acked.is_none() {
            return false;
        }
        if self.role == Role::Canvas {
            return true;
        }
        let host = self.screen.bounds;
        let logical = logical_rect(self.bounds, host, self.screen.size);
        let extent = logical_rect(usable.unwrap_or(host), host, self.screen.size);
        let resized = surface
            .pixels
            .is_some_and(|p| (p.width, p.height) != (self.bounds.width, self.bounds.height));
        // Unmapping the grabbed surface would end the compositor's implicit grab.
        if self.role == Role::Pill
            && !resized
            && pointer.held_surface() == Some(&surface.wl.id())
            && let (Some(pixels), Some(current)) = (surface.pixels, surface.placement)
        {
            if pixels == self.bounds {
                return true;
            }
            // Rounding two edges independently can change the logical size by
            // one at fractional scale. Keep the mapped viewport during a grab.
            let size = current.bounds;
            let moved = Rect {
                x: logical
                    .x
                    .clamp(0, extent.width.saturating_sub(size.width) as i32),
                y: logical
                    .y
                    .clamp(0, extent.height.saturating_sub(size.height) as i32),
                ..size
            };
            pointer.before_move(pixels);
            surface.placement = Some(Placement::new(self.role, moved, extent));
            surface.pixels = Some(self.bounds);
            surface.place();
            if let Some(display) = &shell.kwin_display {
                display.sync(&shell.qh, (surface.wl.id(), self.bounds));
            }
            return true;
        }
        let placement = Placement::new(self.role, logical, extent);
        if !resized && surface.placement == Some(placement) {
            return surface.pixels.is_some() || configure.matches(logical);
        }
        // KWin moves the old buffer as soon as a mapped layer's geometry
        // commits, and may not configure a margin-only move. Give each new
        // placement its own configure serial and keep the old pixels in place.
        if surface.pixels.is_some() {
            surface.revoke(shell);
            self.previous = self.surface.take();
            self.buffers.invalidate();
        }
        self.surface = Some(Surface::new(
            shell,
            &self.screen,
            self.role,
            Some(placement),
        ));
        self.dirty = true;
        false
    }

    pub fn show(&mut self, shell: &Shell, can_upload: bool) -> ResultOf<()> {
        let surface = self.surface.as_mut().unwrap();
        let moved = surface.pixels != Some(self.bounds);
        if !self.dirty && surface.input == self.input && !moved {
            return Ok(());
        }
        if !self.dirty {
            surface.region(shell, self.input);
            surface.wl.commit();
            return Ok(());
        }
        let integer_scale = if surface.viewport.is_none() {
            let host = self.screen.bounds;
            let (w, h) = self.screen.size;
            let scale = host.width / w;
            if scale == 0
                || w * scale != host.width
                || h * scale != host.height
                || (scale > 1 && surface.wl.version() < 3)
                || !self.bounds.width.is_multiple_of(scale)
                || !self.bounds.height.is_multiple_of(scale)
            {
                return Err(OverlayError::Unavailable(
                    "compositor lacks wp_viewporter for fractional scaling".into(),
                ));
            }
            Some(scale)
        } else {
            None
        };
        let upload = if can_upload && surface.ready.load(Ordering::Relaxed) {
            self.buffers.acquire()?
        } else {
            None
        };
        let Some(upload) = upload else {
            // A changed contour cannot wait for configure, frame or release.
            if surface.input != self.input || moved {
                surface.revoke(shell);
            }
            return Ok(());
        };
        if let Some(old) = self.previous.take() {
            // Destroy alone can leave the wider Pill visible for one frame
            // on KWin. Unmap it in the same flush as the replacement.
            old.wl.attach(None, 0, 0);
            old.wl.commit();
        }
        let logical = surface.placement.map_or_else(
            || logical_rect(self.bounds, self.screen.bounds, self.screen.size),
            |p| p.bounds,
        );
        if let Some(viewport) = &surface.viewport {
            viewport.set_destination(logical.width as i32, logical.height as i32);
        } else if let Some(scale) = integer_scale
            && surface.wl.version() >= 3
        {
            surface.wl.set_buffer_scale(scale as i32);
        }
        surface.pixels = Some(self.bounds);
        if moved || surface.input != self.input {
            surface.region(shell, self.input);
        }
        surface.wl.attach(Some(upload.buffer), 0, 0);
        for rect in upload.damage {
            damage_surface(&surface.wl, rect, self.bounds, logical);
        }
        surface.ready.store(false, Ordering::Relaxed);
        surface.wl.frame(&shell.qh, surface.ready.clone());
        surface.wl.commit();
        self.dirty = false;
        Ok(())
    }

    pub fn layout_pending(&self) -> bool {
        self.surface.as_ref().is_none_or(|surface| {
            surface.pixels != Some(self.bounds) || surface.input != self.input
        })
    }

    pub fn mapped(&self) -> bool {
        !self.dirty
    }

    pub fn frame_ready(&self) -> bool {
        self.mapped()
            && self
                .surface
                .as_ref()
                .is_some_and(|s| s.ready.load(Ordering::Relaxed))
    }
}

fn damage_surface(wl: &WlSurface, rect: IntRect, pixels: Rect, logical: Rect) {
    if wl.version() >= 4 {
        wl.damage_buffer(
            rect.x(),
            rect.y(),
            rect.width() as i32,
            rect.height() as i32,
        );
    } else {
        // Damage is surface-local on older compositors. Round both edges
        // outwards so a single pixel survives fractional viewport scaling.
        let axis = |start: i32, end: i32, src: u32, dst: u32| {
            let near = start as u64 * u64::from(dst) / u64::from(src);
            let far = (end as u64 * u64::from(dst)).div_ceil(u64::from(src));
            (near as i32, (far - near) as i32)
        };
        let (x, w) = axis(rect.x(), rect.right(), pixels.width, logical.width);
        let (y, h) = axis(rect.y(), rect.bottom(), pixels.height, logical.height);
        wl.damage(x, y, w, h);
    }
}

pub(super) fn logical_rect(bounds: Rect, host: Rect, size: (u32, u32)) -> Rect {
    let axis = |start: i32, extent: u32, physical: u32, logical: u32| {
        let edge =
            |n: i32| (f64::from(n) * f64::from(logical) / f64::from(physical)).round() as i32;
        let near = edge(start);
        (near, (edge(start + extent as i32) - near).max(1) as u32)
    };
    let (x, width) = axis(bounds.x - host.x, bounds.width, host.width, size.0);
    let (y, height) = axis(bounds.y - host.y, bounds.height, host.height, size.1);
    Rect {
        x,
        y,
        width,
        height,
    }
}

// wl_region is integral in destination coordinates. Sample cell centres
// through the same inverse viewport used by the final pointer hit test.
pub(super) fn input_runs(
    shape: InputShape,
    logical: Rect,
    pixels: Rect,
    mut add: impl FnMut(Rect),
) {
    let map = |pos: i32, dst: u32, src: u32| {
        ((f64::from(pos) + 0.5) * f64::from(src) / f64::from(dst)).floor() as i32
    };
    let mut pending: Option<Rect> = None;
    for y in 0..logical.height as i32 {
        let py = map(y, logical.height, pixels.height);
        let hit = |x: &i32| shape.contains(map(*x, logical.width, pixels.width), py);
        let mut xs = 0..logical.width as i32;
        let Some(x) = xs.find(hit) else { continue };
        let width = (xs.rfind(hit).unwrap_or(x) - x + 1) as u32;
        if let Some(r) = &mut pending
            && r.x == x
            && r.width == width
        {
            r.height += 1;
        } else if let Some(r) = pending.replace(Rect {
            x,
            y,
            width,
            height: 1,
        }) {
            add(r);
        }
    }
    if let Some(r) = pending {
        add(r);
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Placement {
    bounds: Rect,
    anchor: Anchor,
    margins: [i32; 4],
}

impl Placement {
    fn new(role: Role, bounds: Rect, extent: Rect) -> Self {
        let right = extent.width as i32 - bounds.x - bounds.width as i32;
        let bottom = extent.height as i32 - bounds.y - bounds.height as i32;
        let mut anchor = if bounds.y <= bottom {
            Anchor::Top
        } else {
            Anchor::Bottom
        };
        if role == Role::Pill {
            // Speech grows leftward from Stop, including from a centered Pill.
            anchor |= Anchor::Right;
        } else if role == Role::Companion || (right - bounds.x).abs() > 1 {
            anchor |= if bounds.x <= right {
                Anchor::Left
            } else {
                Anchor::Right
            };
        }
        let margin = |edge, value| if anchor.contains(edge) { value } else { 0 };
        Self {
            bounds,
            anchor,
            margins: [
                margin(Anchor::Top, bounds.y),
                margin(Anchor::Right, right),
                margin(Anchor::Bottom, bottom),
                margin(Anchor::Left, bounds.x),
            ],
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Configure {
    acked: Option<u32>,
    size: (u32, u32),
}

impl Configure {
    fn matches(self, bounds: Rect) -> bool {
        // Zero leaves the corresponding dimension up to the client.
        (self.size.0 == 0 || self.size.0 == bounds.width)
            && (self.size.1 == 0 || self.size.1 == bounds.height)
    }
}

/// Dropping the role and wl_surface unmaps the layer before a capture. On
/// restore the new role goes through an empty commit and configure again.
struct Surface {
    wl: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    configure: Arc<Mutex<Configure>>,
    ready: Arc<AtomicBool>,
    placement: Option<Placement>,
    pixels: Option<Rect>,
    input: Option<InputShape>,
}

impl Surface {
    fn new(shell: &Shell, screen: &Screen, role: Role, placement: Option<Placement>) -> Self {
        let wl = shell.compositor.create_surface(&shell.qh, ());
        let configure = Arc::new(Mutex::new(Configure::default()));
        let namespace = match role {
            Role::Canvas => "deskdive-canvas",
            Role::Pill => "deskdive-pill",
            Role::Companion => "deskdive-companion",
            Role::Panel => "deskdive-panel",
        };
        let layer = shell.shell.get_layer_surface(
            &wl,
            Some(&screen.output),
            Layer::Overlay,
            namespace.into(),
            &shell.qh,
            configure.clone(),
        );
        layer.set_exclusive_zone(if role == Role::Canvas { -1 } else { 0 });
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        let viewport = shell
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&wl, &shell.qh, ()));
        let mut surface = Self {
            wl,
            layer,
            viewport,
            configure,
            ready: Arc::new(AtomicBool::new(true)),
            placement,
            pixels: None,
            input: None,
        };
        surface.region(shell, None);
        surface.place();
        surface
    }

    fn region(&mut self, shell: &Shell, input: Option<InputShape>) {
        let region = shell.compositor.create_region(&shell.qh, ());
        if let Some(mask) = input {
            let logical = self.placement.unwrap().bounds;
            let pixels = self.pixels.unwrap();
            input_runs(mask, logical, pixels, |r| {
                region.add(r.x, r.y, r.width as i32, r.height as i32)
            });
        }
        self.wl.set_input_region(Some(&region));
        region.destroy();
        self.input = input;
    }

    fn revoke(&mut self, shell: &Shell) {
        if self.input.is_some() {
            self.region(shell, None);
            self.wl.commit();
        }
    }

    fn place(&self) {
        if let Some(p) = self.placement {
            if self.pixels.is_none() {
                self.layer.set_size(p.bounds.width, p.bounds.height);
            }
            self.layer.set_anchor(p.anchor);
            let [top, right, bottom, left] = p.margins;
            self.layer.set_margin(top, right, bottom, left);
        } else {
            // Probe the work area. Only Canvas extends behind reserved strips.
            self.layer.set_anchor(Anchor::all());
            self.layer.set_size(0, 0);
        }
        self.wl.commit();
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        self.layer.destroy();
        self.wl.destroy();
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);

impl Dispatch<ZwlrLayerSurfaceV1, Arc<Mutex<Configure>>> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        configure: &Arc<Mutex<Configure>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                *configure.lock().unwrap() = Configure {
                    acked: Some(serial),
                    size: (width, height),
                };
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Arc<AtomicBool>> for State {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        ready: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        ready.store(true, Ordering::Relaxed);
    }
}

#[test]
fn pill_keeps_the_stop_edge_anchored_during_expansion() {
    let extent = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    for width in [195, 306, 387, 433, 448, 195] {
        let bounds = Rect {
            x: 737 - width as i32,
            y: 18,
            width,
            height: 44,
        };
        let placement = Placement::new(Role::Pill, bounds, extent);
        assert_eq!(placement.anchor, Anchor::Top | Anchor::Right);
        assert_eq!(placement.margins, [18, 543, 0, 0]);
    }
}

#[test]
fn resize_waits_for_its_own_configure_before_upload() -> ResultOf<()> {
    use std::os::unix::net::UnixStream;

    let (client, _server) = UnixStream::pair().unwrap();
    let conn = Connection::from_socket(client).unwrap();
    let queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let registry = conn.display().get_registry(&qh, ());
    let shell = Shell {
        compositor: registry.bind(1, 4, &qh, ()),
        shell: registry.bind(2, 3, &qh, ()),
        shm: registry.bind(3, 1, &qh, ()),
        viewporter: Some(registry.bind(4, 1, &qh, ())),
        kwin_display: None,
        qh: qh.clone(),
    };
    let screen = Screen {
        id: "left".into(),
        output: registry.bind(5, 3, &qh, 5),
        bounds: Rect {
            x: -1280,
            y: 0,
            width: 1280,
            height: 720,
        },
        scale: 1.,
        size: (1280, 720),
    };
    let configure = |surface: &Surface, serial, width, height| {
        State::event(
            &mut State::default(),
            &surface.layer,
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            },
            &surface.configure,
            &conn,
            &qh,
        );
    };
    let initial = Rect {
        x: -738,
        y: 18,
        width: 195,
        height: 44,
    };
    let mut plane = Plane::new(&shell, &screen, Role::Pill, initial)?;
    let mut pointer = Pointer::default();
    assert!(!plane.prepare(&shell, None, &mut pointer));
    configure(plane.surface.as_ref().unwrap(), 1, 1280, 720);
    let (_, usable) = plane.usable_size().unwrap();
    assert_eq!(usable, screen.bounds);
    // First map, resize, then move by margin alone.
    for (serial, width, y) in [(2, 195, 18), (3, 306, 18), (4, 306, 26)] {
        let bounds = Rect {
            x: -543 - width as i32,
            y,
            width,
            ..initial
        };
        let image = Pixmap::new(width, 44).unwrap();
        plane.update(&shell, &image, bounds, bounds, None)?;
        plane.input = Some(InputShape {
            rect: Rect {
                x: 0,
                y: 0,
                ..bounds
            },
            radius_px: 22,
        });
        assert!(!plane.prepare(&shell, Some(usable), &mut pointer));
        if serial > 2 {
            let old = plane.previous.as_ref().unwrap();
            assert_ne!(plane.surface.as_ref().unwrap().wl.id(), old.wl.id());
            assert!(old.input.is_none());
            configure(old, serial + 10, width, 44);
        }
        assert!(!plane.prepare(&shell, Some(usable), &mut pointer));
        configure(plane.surface.as_ref().unwrap(), serial + 20, 1280, 720);
        let ready = plane.prepare(&shell, Some(usable), &mut pointer);
        assert!(!ready);
        plane.show(&shell, ready)?;
        assert!(!plane.mapped());
        assert!(plane.usable_size().is_none());
        configure(plane.surface.as_ref().unwrap(), serial, width, 44);
        assert!(plane.prepare(&shell, Some(usable), &mut pointer));
        plane.show(&shell, true)?;
        assert!(plane.mapped());
        assert!(!plane.frame_ready());
        assert!(!plane.layout_pending());
        assert!(plane.previous.is_none());
        assert!(plane.prepare(&shell, Some(usable), &mut pointer));

        if serial == 2 {
            // Move the mapped Pill while its frame callback is outstanding.
            // Keep the button down for the following speech expansion too.
            let id = plane.surface.as_ref().unwrap().wl.id();
            pointer.enter(id.clone(), (61., 22.));
            pointer.button(true);
            pointer.motion((303., 342.));
            pointer.pending.clear();
            let moved = Rect {
                x: -496,
                y: 338,
                ..bounds
            };
            plane.update(&shell, &image, moved, moved, None)?;
            assert!(plane.prepare(&shell, Some(usable), &mut pointer));
            plane.show(&shell, true)?;
            let surface = plane.surface.as_ref().unwrap();
            assert_eq!(surface.wl.id(), id);
            assert_eq!(surface.placement.unwrap().margins, [338, 301, 0, 0]);
            assert_eq!(surface.pixels, Some(moved));
            assert_eq!(pointer.held_surface(), Some(&id));
            assert!(pointer.pending.is_empty());
            assert!(plane.previous.is_none() && !plane.layout_pending());
            pointer.motion((304., 343.));
            let (id, pos, action) = pointer.pending.pop().unwrap();
            assert!(matches!(
                plane.input(&id, pos, action),
                Some(super::UiInput::Motion(-434, 361))
            ));
        }
    }
    // Both 306px slots are still held, even after the frame callback.
    plane
        .surface
        .as_ref()
        .unwrap()
        .ready
        .store(true, Ordering::Relaxed);
    assert!(plane.frame_ready());
    plane.dirty = true;
    assert!(!plane.frame_ready());
    plane.input = None;
    plane.show(&shell, true)?;
    assert!(!plane.mapped());
    assert!(plane.surface.as_ref().unwrap().input.is_none());
    Ok(())
}

#[test]
fn damage_uses_buffer_pixels_or_outward_rounded_surface_coordinates() {
    use std::{io::Read, os::unix::net::UnixStream};

    let pixels = Rect {
        x: -90,
        y: 30,
        width: 9,
        height: 8,
    };
    let logical = Rect {
        x: 100,
        y: 20,
        width: 6,
        height: 4,
    };
    let rect = IntRect::from_xywh(1, 1, 1, 2).unwrap();
    for (version, opcode, bounds) in [(4, 9, [1, 1, 1, 2]), (3, 2, [0, 0, 2, 2])] {
        let (client, mut server) = UnixStream::pair().unwrap();
        {
            let conn = Connection::from_socket(client).unwrap();
            let queue = conn.new_event_queue::<State>();
            let qh = queue.handle();
            let compositor: WlCompositor =
                conn.display()
                    .get_registry(&qh, ())
                    .bind(1, version, &qh, ());
            damage_surface(&compositor.create_surface(&qh, ()), rect, pixels, logical);
            conn.flush().unwrap();
        }
        let mut bytes = Vec::new();
        server.read_to_end(&mut bytes).unwrap();
        // Last request: wl_surface object id, size/opcode, x, y, width, height.
        let tail = &bytes[bytes.len() - 20..];
        let words: [i32; 5] =
            std::array::from_fn(|i| i32::from_ne_bytes(tail.as_chunks::<4>().0[i]));
        assert_eq!(words[0], (24 << 16) | opcode);
        assert_eq!(words[1..], bounds);
    }
}
