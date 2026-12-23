//! ARGB surfaces with server-side backing pixmaps. The Canvas never has an
//! input region. The Pill is only explicitly focused while editing.

use core::ffi::{c_int, c_short, c_ulong};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tiny_skia::Pixmap;
use x11rb::{
    connection::Connection,
    cookie::VoidCookie,
    image::{Image, ImageOrder},
    protocol::{
        Event,
        composite::ConnectionExt as _,
        randr::{ConnectionExt as _, NotifyMask},
        render::ConnectionExt as _,
        shape::{ConnectionExt as _, SK, SO},
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xinput::{self, ConnectionExt as _, Device, XIEventMask as Mask},
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
            ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
            GetInputFocusReply, InputFocus, KeyButMask, NotifyDetail, NotifyMode, PixmapWrapper,
            PropMode, Rectangle, StackMode, Visualid, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::{
    native::{DrawUpdate, Surfaces, UiInput},
    *,
};
use crate::desktop::{
    InputSource,
    x11::{CANVAS_ATOM, HideHook, HudRegistration, PANEL_ATOM, PILL_ATOM, XInputSources, keyboard},
};

type XResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn backend(error: impl std::fmt::Display) -> OverlayError {
    OverlayError::Backend(error.to_string())
}

pub(super) struct Windows {
    conn: Rc<RustConnection>,
    xkb: bool,
    screen: usize,
    root: Window,
    canvas: Layer,
    pill: Layer,
    panel: Layer,
    panel_open: bool,
    panel_mapped: bool,
    input_mask: InputMask,
    panel_mask: InputMask,
    face: FaceKind,
    review_viewport: Option<Rect>,
    reset: bool,
    work: WorkArea,
    monitors: std::cell::RefCell<Vec<crate::desktop::MonitorInfo>>,
    gc: Gcontext,
    timestamp_atom: u32,
    queued: VecDeque<Event>,
    queued_pre_marker: usize,
    state: u32,
    above: u32,
    cm: u32,
    compositor: bool,
    visible: bool,
    check_cm_at: Option<Instant>,
    can_reconstruct: bool,
    target: Option<GetInputFocusReply>,
    registration: Option<HudRegistration>,
    sources: XInputSources,
    wake_rx: UnixStream,
    wake_tx: Arc<UnixStream>,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputMask {
    Bounding,
    Exact(Option<InputShape>),
}

impl InputMask {
    fn apply<'a>(
        self,
        c: &'a Rc<RustConnection>,
        window: Window,
    ) -> XResult<VoidCookie<'a, Rc<RustConnection>>> {
        Ok(match self {
            Self::Bounding => {
                c.shape_combine(SO::SET, SK::INPUT, SK::BOUNDING, window, 0, 0, window)?
            }
            Self::Exact(region) => {
                let mut rows = Vec::new();
                if let Some(shape) = region {
                    let r = shape.rect;
                    for y in r.y..r.y + r.height as i32 {
                        let inset = (0..=r.width as i32 / 2)
                            .find(|x| shape.contains(r.x + x, y))
                            .unwrap_or_default();
                        rows.push(Rectangle {
                            x: (r.x + inset) as i16,
                            y: y as i16,
                            width: (r.width - 2 * inset as u32) as u16,
                            height: 1,
                        });
                    }
                }
                c.shape_rectangles(
                    SO::SET,
                    SK::INPUT,
                    ClipOrdering::UNSORTED,
                    window,
                    0,
                    0,
                    &rows,
                )?
            }
        })
    }
}

struct Layer {
    window: Window,
    backing: Option<BackingPixmap>,
}

struct BackingPixmap {
    id: PixmapWrapper<Rc<RustConnection>>,
    bounds: Rect,
}

// Keep all cookies until one server barrier acknowledges the entire frame.
struct Frame<'c> {
    conn: &'c Rc<RustConnection>,
    gc: Gcontext,
    pending: Vec<VoidCookie<'c, Rc<RustConnection>>>,
}

impl<'c> Frame<'c> {
    fn new(conn: &'c Rc<RustConnection>, gc: Gcontext) -> Self {
        Self {
            conn,
            gc,
            pending: Vec::new(),
        }
    }

    fn draw(
        &mut self,
        layer: &mut Layer,
        pixels: &Pixmap,
        bounds: Rect,
        damage: Option<&[Rect]>,
        solid: bool,
    ) -> XResult<()> {
        if (pixels.width(), pixels.height()) != (bounds.width, bounds.height) {
            return Err("X11 raster does not match window bounds".into());
        }
        let old = layer.backing.as_ref().map(|b| b.bounds);
        let resized = old.is_none_or(|b| (b.width, b.height) != (bounds.width, bounds.height));
        let c = self.conn;
        let window = layer.window;
        if resized {
            let id = c.generate_id()?;
            c.create_pixmap(
                32,
                id,
                window,
                bounds.width.try_into()?,
                bounds.height.try_into()?,
            )?
            .check()?;
            layer.backing = Some(BackingPixmap {
                id: PixmapWrapper::for_pixmap(c.clone(), id),
                bounds,
            });
        }
        let backing = layer.backing.as_mut().unwrap();
        backing.bounds = bounds;
        let pixmap = backing.id.pixmap();
        let full = [Rect {
            x: 0,
            y: 0,
            ..bounds
        }];
        let regions = if resized {
            &full
        } else {
            damage.unwrap_or(&full)
        };
        for &region in regions {
            if let Some(r) = clip(region, bounds)? {
                let image = native_image(c, pixels, r, solid)?;
                self.pending
                    .extend(image.put(c, pixmap, self.gc, r.x, r.y)?);
            }
        }
        if resized {
            // The server also uses the retained pixels while remapping, before
            // the event loop has an opportunity to handle Expose.
            self.pending.push(c.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
            )?);
        }
        if old != Some(bounds) {
            self.pending.push(
                c.configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(bounds.x)
                        .y(bounds.y)
                        .width(bounds.width)
                        .height(bounds.height),
                )?,
            );
        }
        if solid {
            self.pending.push(c.shape_rectangles(
                SO::SET,
                SK::BOUNDING,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &opaque_regions(pixels),
            )?);
        } else if damage.is_none() || resized {
            self.pending
                .push(c.shape_mask(SO::SET, SK::BOUNDING, window, 0, 0, x11rb::NONE)?);
        }
        for &region in regions {
            self.repair(layer, region)?;
        }
        Ok(())
    }

    fn repair(&mut self, layer: &Layer, region: Rect) -> XResult<()> {
        if let Some(backing) = &layer.backing
            && let Some(r) = clip(region, backing.bounds)?
        {
            self.pending.push(self.conn.copy_area(
                backing.id.pixmap(),
                layer.window,
                self.gc,
                r.x,
                r.y,
                r.x,
                r.y,
                r.width,
                r.height,
            )?);
        }
        Ok(())
    }

    fn finish(self) -> XResult<()> {
        if !self.pending.is_empty() {
            self.conn.sync()?;
            for request in self.pending {
                request.check()?;
            }
        }
        Ok(())
    }
}

// Damage and Expose coordinates are local, even for a layer on a second monitor.
fn clip(region: Rect, bounds: Rect) -> XResult<Option<Rectangle>> {
    let x = region.x.max(0);
    let y = region.y.max(0);
    let right = region
        .x
        .saturating_add_unsigned(region.width)
        .min(bounds.width as i32);
    let bottom = region
        .y
        .saturating_add_unsigned(region.height)
        .min(bounds.height as i32);
    if right <= x || bottom <= y {
        return Ok(None);
    }
    Ok(Some(Rectangle {
        x: x.try_into()?,
        y: y.try_into()?,
        width: (right - x).try_into()?,
        height: (bottom - y).try_into()?,
    }))
}

fn native_image(
    conn: &RustConnection,
    pixels: &Pixmap,
    r: Rectangle,
    solid: bool,
) -> XResult<Image<'static>> {
    let mut image = Image::allocate_native(r.width, r.height, 32, conn.setup())?;
    let little = image.byte_order() == ImageOrder::LsbFirst;
    let stride = pixels.width() as usize * 4;
    let start = r.y as usize * stride + r.x as usize * 4;
    let width = usize::from(r.width) * 4;
    for (source, dest) in pixels.data()[start..]
        .chunks(stride)
        .zip(image.data_mut().chunks_mut(width))
    {
        for (&[r, g, b, a], out) in source[..width]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dest.as_chunks_mut::<4>().0)
        {
            // Shape supplies the binary silhouette without a compositor.
            // Straight colour keeps antialiased ink from turning black.
            let [r, g, b, a] = if solid && a != 255 {
                if a < 128 {
                    [0; 4]
                } else {
                    let ink =
                        |v: u8| ((u16::from(v) * 255 + u16::from(a) / 2) / u16::from(a)) as u8;
                    [ink(r), ink(g), ink(b), 255]
                }
            } else {
                [r, g, b, a]
            };
            *out = if little { [b, g, r, a] } else { [a, r, g, b] };
        }
    }
    Ok(image)
}

fn argb_visual(conn: &RustConnection, screen: usize) -> XResult<Visualid> {
    let formats = conn.render_query_pict_formats()?.reply()?;
    for visual in formats.screens[screen]
        .depths
        .iter()
        .filter(|d| d.depth == 32)
        .flat_map(|d| &d.visuals)
    {
        if formats.formats.iter().any(|f| {
            let d = &f.direct;
            f.id == visual.format
                && (d.red_shift, d.green_shift, d.blue_shift, d.alpha_shift) == (16, 8, 0, 24)
                && (d.red_mask, d.green_mask, d.blue_mask, d.alpha_mask) == (255, 255, 255, 255)
        }) {
            return Ok(visual.visual);
        }
    }
    Err("XRender ARGB32".into())
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        Self::connect().map_err(|e| OverlayError::Unavailable(e.to_string()))
    }

    fn connect() -> XResult<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let version = conn.shape_query_version()?.reply()?;
        if (version.major_version, version.minor_version) < (1, 1) {
            return Err("ShapeInput 1.1".into());
        }
        let visual = argb_visual(&conn, screen)?;
        let cmap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, cmap, root, visual)?
            .check()?;
        let atom =
            |name: &[u8]| -> XResult<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        let cm = atom(format!("_NET_WM_CM_S{screen}").as_bytes())?;
        // Subscribe before taking the initial snapshot so a manager restart
        // cannot be lost between the two. Older servers can lack XFixes.
        let watches_cm = conn
            .xfixes_query_version(1, 0)
            .is_ok_and(|cookie| cookie.reply().is_ok())
            && conn
                .xfixes_select_selection_input(
                    root,
                    cm,
                    SelectionEventMask::SET_SELECTION_OWNER
                        | SelectionEventMask::SELECTION_WINDOW_DESTROY
                        | SelectionEventMask::SELECTION_CLIENT_CLOSE,
                )?
                .check()
                .is_ok();
        let compositor = conn.get_selection_owner(cm)?.reply()?.owner != x11rb::NONE;
        // argb_visual already verified a usable Render format.
        let can_reconstruct = conn.composite_query_version(0, 4).is_ok_and(|cookie| {
            cookie
                .reply()
                .is_ok_and(|v| (v.major_version, v.minor_version) >= (0, 2))
        });
        let timestamp_atom = atom(b"_DESKDIVE_PRESENTED")?;
        let state = atom(b"_NET_WM_STATE")?;
        let above = atom(b"_NET_WM_STATE_ABOVE")?;
        let protocols = atom(b"WM_PROTOCOLS")?;
        let make = |tag: &[u8], events: EventMask| -> XResult<Window> {
            let id = conn.generate_id()?;
            let attrs = CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .override_redirect(1)
                .colormap(cmap)
                .event_mask(events | EventMask::PROPERTY_CHANGE | EventMask::EXPOSURE);
            conn.create_window(
                32,
                id,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &attrs,
            )?
            .check()?;
            conn.change_property32(PropMode::REPLACE, id, atom(tag)?, AtomEnum::CARDINAL, &[1])?
                .check()?;
            conn.change_property32(PropMode::REPLACE, id, state, AtomEnum::ATOM, &[above])?
                .check()?;
            // ICCCM InputHint=false. Do not advertise WM_TAKE_FOCUS.
            conn.change_property32(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, 0, 0, 0, 0, 0, 0, 0, 0],
            )?
            .check()?;
            conn.change_property32(PropMode::REPLACE, id, protocols, AtomEnum::ATOM, &[])?
                .check()?;
            Ok(id)
        };
        let canvas = make(CANVAS_ATOM, EventMask::NO_EVENT)?;
        conn.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            canvas,
            0,
            0,
            &[],
        )?
        .check()?;
        let pill = make(
            PILL_ATOM,
            EventMask::KEY_PRESS
                | EventMask::FOCUS_CHANGE
                | EventMask::ENTER_WINDOW
                | EventMask::LEAVE_WINDOW
                | EventMask::POINTER_MOTION,
        )?;
        let panel = make(PANEL_ATOM, EventMask::LEAVE_WINDOW)?;
        conn.change_property32(
            PropMode::REPLACE,
            panel,
            atom(PILL_ATOM)?,
            AtomEnum::CARDINAL,
            &[1],
        )?
        .check()?;
        conn.xinput_xi_select_events(
            panel,
            &[xinput::EventMask {
                deviceid: Device::ALL_MASTER.into(),
                mask: vec![Mask::BUTTON_PRESS | Mask::BUTTON_RELEASE | Mask::MOTION],
            }],
        )?
        .check()?;
        let sources = XInputSources::query(&conn)?;
        conn.xinput_xi_select_events(
            pill,
            &[
                xinput::EventMask {
                    deviceid: Device::ALL_MASTER.into(),
                    mask: vec![Mask::BUTTON_PRESS | Mask::BUTTON_RELEASE | Mask::MOTION],
                },
                xinput::EventMask {
                    deviceid: Device::ALL.into(),
                    mask: vec![Mask::HIERARCHY],
                },
            ],
        )?
        .check()?;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::STRUCTURE_NOTIFY
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::PROPERTY_CHANGE,
            ),
        )?
        .check()?;
        if let Ok(cookie) = conn.randr_select_input(
            root,
            NotifyMask::SCREEN_CHANGE
                | NotifyMask::OUTPUT_CHANGE
                | NotifyMask::CRTC_CHANGE
                | NotifyMask::RESOURCE_CHANGE,
        ) {
            let _ = cookie.check();
        }
        let work = WorkArea {
            current: atom(b"_NET_CURRENT_DESKTOP")?,
            area: atom(b"_NET_WORKAREA")?,
            clients: atom(b"_NET_CLIENT_LIST")?,
            partial: atom(b"_NET_WM_STRUT_PARTIAL")?,
            strut: atom(b"_NET_WM_STRUT")?,
            desktop: atom(b"_NET_WM_DESKTOP")?,
        };
        let gc = conn.generate_id()?;
        conn.create_gc(gc, canvas, &CreateGCAux::new().graphics_exposures(0))?
            .check()?;
        let (wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;
        Ok(Self {
            wake_rx,
            wake_tx: Arc::new(wake_tx),
            xkb: keyboard::enable_xkb(&conn),
            conn: Rc::new(conn),
            screen,
            root,
            canvas: Layer {
                window: canvas,
                backing: None,
            },
            pill: Layer {
                window: pill,
                backing: None,
            },
            panel: Layer {
                window: panel,
                backing: None,
            },
            panel_open: false,
            panel_mapped: false,
            input_mask: InputMask::Bounding,
            panel_mask: InputMask::Exact(None),
            face: FaceKind::Pill,
            review_viewport: None,
            reset: false,
            work,
            monitors: Default::default(),
            gc,
            timestamp_atom,
            queued: VecDeque::new(),
            queued_pre_marker: 0,
            state,
            above,
            cm,
            compositor,
            visible: false,
            check_cm_at: (!watches_cm).then(Instant::now),
            can_reconstruct,
            target: None,
            registration: None,
            sources,
        })
    }

    // Some WMs (including Metacity) rebuild _NET_WM_STATE on MapNotify.
    // Append only the missing atom so WM-owned flags survive the update.
    fn ensure_above(&self, id: Window) -> XResult<()> {
        let flags = self
            .conn
            .get_property(false, id, self.state, AtomEnum::ATOM, 0, 128)?
            .reply()?;
        if !flags
            .value32()
            .is_some_and(|mut flags| flags.any(|atom| atom == self.above))
        {
            self.conn
                .change_property32(
                    PropMode::APPEND,
                    id,
                    self.state,
                    AtomEnum::ATOM,
                    &[self.above],
                )?
                .check()?;
        }
        Ok(())
    }

    fn raise(&self) -> XResult<()> {
        for id in [self.canvas.window, self.pill.window, self.panel.window] {
            self.conn
                .configure_window(id, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?
                .check()?;
        }
        Ok(())
    }

    fn composited(&self) -> XResult<bool> {
        Ok(self.conn.get_selection_owner(self.cm)?.reply()?.owner != x11rb::NONE)
    }

    fn show(&mut self, visible: bool) -> XResult<()> {
        // Disarm before any unmap can fail. Re-arm only once all
        // surfaces and their stacking order have been restored.
        let was_visible = self.visible;
        self.visible = false;
        let pill = self.pill.window;
        let c = &self.conn;
        for window in [pill, self.panel.window] {
            InputMask::Exact(None).apply(c, window)?.check()?;
        }
        if visible {
            // A simultaneous capture must see the registration before MapWindow.
            if let Some(registration) = &self.registration {
                registration.visible(true);
            }
            for id in [self.canvas.window, self.pill.window]
                .into_iter()
                .chain(self.panel_open.then_some(self.panel.window))
            {
                c.map_window(id)?.check()?;
                self.ensure_above(id)?;
            }
            self.raise()?;
            if let Some(registration) = &self.registration {
                registration.after_remap(c)?;
            }
            if self.panel_open {
                self.panel_mask.apply(c, self.panel.window)?.check()?;
            }
            if self.pill.backing.is_some() {
                self.input_mask.apply(c, pill)?.check()?;
            }
        } else {
            if let Some(registration) = &self.registration {
                registration.before_unmap(c)?;
            }
            c.unmap_window(self.panel.window)?.check()?;
            c.unmap_window(self.pill.window)?.check()?;
            c.unmap_window(self.canvas.window)?.check()?;
        }
        c.sync()?;
        self.visible = visible;
        self.panel_mapped = visible && self.panel_open;
        if !visible {
            if was_visible {
                // Allow the compositor or exposed clients to repaint before capture.
                let delay = if self.composited()? { 34 } else { 50 };
                std::thread::sleep(Duration::from_millis(delay));
                c.sync()?;
            }
            if let Some(registration) = &self.registration {
                registration.visible(false);
            }
        }
        Ok(())
    }

    fn editing(&mut self, active: bool) -> XResult<()> {
        let c = &self.conn;
        if active && self.target.is_none() {
            let target = c.get_input_focus()?.reply()?;
            c.set_input_focus(
                InputFocus::POINTER_ROOT,
                self.pill.window,
                x11rb::CURRENT_TIME,
            )?
            .check()?;
            self.target = Some(target);
        } else if !active
            && let Some(target) = self.target.take()
            && c.get_input_focus()?.reply()?.focus == self.pill.window
        {
            // Do not steal focus back if the user switched applications.
            c.set_input_focus(target.revert_to, target.focus, x11rb::CURRENT_TIME)?
                .check()?;
        }
        Ok(())
    }

    // PropertyNotify uses the same server clock as ButtonPress. The checked
    // write is a barrier after the pixels and mapping, not an animation tick.
    fn timestamp(&mut self) -> XResult<u32> {
        let marker = self.conn.change_property32(
            PropMode::REPLACE,
            self.pill.window,
            self.timestamp_atom,
            AtomEnum::CARDINAL,
            &[1],
        )?;
        let sequence = marker.sequence_number() as u16;
        marker.check()?;
        while let Some(event) = self.conn.poll_for_event()? {
            if let Event::PropertyNotify(e) = &event
                && e.window == self.pill.window
                && e.atom == self.timestamp_atom
                && e.sequence == sequence
            {
                // Queue order also distinguishes presses in the marker's own millisecond.
                self.queued_pre_marker = self.queued.len();
                return Ok(e.time);
            }
            // Earlier events must still reach the next input batch in order.
            self.queued.push_back(event);
        }
        Err("missing HUD presentation timestamp".into())
    }

    fn inputs(&mut self) -> XResult<Vec<UiInput>> {
        let mut inputs = Vec::new();
        let mut restack = false;
        let mut check_cm = self.check_cm_at.is_some_and(|at| Instant::now() >= at);
        let mut frame = Frame::new(&self.conn, self.gc);
        loop {
            let (event, pre_marker) = if let Some(event) = self.queued.pop_front() {
                let before = self.queued_pre_marker > 0;
                if before {
                    self.queued_pre_marker -= 1;
                }
                (event, before)
            } else if let Some(event) = self.conn.poll_for_event()? {
                (event, false)
            } else {
                break;
            };
            match event {
                Event::Expose(e) => {
                    let layer = if e.window == self.canvas.window {
                        &self.canvas
                    } else if e.window == self.panel.window {
                        &self.panel
                    } else {
                        &self.pill
                    };
                    frame.repair(
                        layer,
                        Rect {
                            x: e.x.into(),
                            y: e.y.into(),
                            width: e.width.into(),
                            height: e.height.into(),
                        },
                    )?;
                }
                Event::XfixesSelectionNotify(e) if e.selection == self.cm => check_cm = true,
                Event::PropertyNotify(e)
                    if [self.work.current, self.work.area, self.work.clients].contains(&e.atom) =>
                {
                    self.monitors.get_mut().clear();
                    inputs.push(UiInput::Redraw);
                }
                Event::PropertyNotify(e) if e.window == self.root => {
                    if e.atom == u32::from(AtomEnum::RESOURCE_MANAGER) {
                        inputs.push(UiInput::Redraw);
                    }
                }
                Event::PropertyNotify(e)
                    if e.atom == self.state
                        && e.state == x11rb::protocol::xproto::Property::NEW_VALUE =>
                {
                    self.ensure_above(e.window)?;
                }
                Event::XinputHierarchy(_) => {
                    self.sources = XInputSources::devices(&self.conn)?;
                }
                Event::EnterNotify(e) if e.event == self.pill.window => {
                    inputs.push(UiInput::Motion(e.root_x.into(), e.root_y.into()));
                }
                Event::LeaveNotify(e)
                    if e.event == self.pill.window && e.mode != NotifyMode::GRAB =>
                {
                    inputs.push(UiInput::Leave);
                }
                Event::MotionNotify(e) if e.event == self.pill.window => {
                    inputs.push(UiInput::Motion(e.root_x.into(), e.root_y.into()));
                }
                Event::XinputMotion(e) if e.event == self.pill.window => {
                    inputs.push(UiInput::Motion(e.root_x >> 16, e.root_y >> 16));
                }
                Event::XinputButtonRelease(e)
                    if e.response_type & 0x80 == 0
                        && e.event == self.pill.window
                        && e.detail == 1
                        && self.sources.physical_pointer(e.sourceid) =>
                {
                    inputs.push(UiInput::Release(e.root_x >> 16, e.root_y >> 16));
                }
                Event::LeaveNotify(e)
                    if e.event == self.panel.window && e.mode != NotifyMode::GRAB =>
                {
                    inputs.push(UiInput::PanelHover(None));
                }
                Event::XinputMotion(e) if e.event == self.panel.window => {
                    let (x, y) = (e.event_x >> 16, e.event_y >> 16);
                    if e.button_mask.first().is_some_and(|b| b & 2 != 0) {
                        inputs.push(UiInput::PanelDrag(x, y, false));
                    } else {
                        inputs.push(UiInput::PanelHover(Some((x, y))));
                    }
                }
                Event::XinputButtonRelease(e)
                    if e.event == self.panel.window
                        && e.detail == 1
                        && e.response_type & 0x80 == 0
                        && self.sources.physical_pointer(e.sourceid) =>
                {
                    inputs.push(UiInput::PanelDrag(e.event_x >> 16, e.event_y >> 16, true));
                }
                Event::XinputButtonPress(e)
                    if e.response_type & 0x80 == 0
                        && !pre_marker
                        && self.visible
                        && self.sources.physical_pointer(e.sourceid)
                        && matches!(e.detail, 4 | 5) =>
                {
                    let delta = if e.detail == 4 { -1 } else { 1 };
                    if e.event == self.panel.window && self.panel_mapped {
                        inputs.push(UiInput::PanelScroll(delta));
                    } else if e.event == self.pill.window
                        && self.face == FaceKind::Trusted
                        && self
                            .review_viewport
                            .is_none_or(|r| r.contains(e.event_x >> 16, e.event_y >> 16))
                    {
                        inputs.push(UiInput::CardScroll(delta));
                    }
                }
                Event::XinputButtonPress(e)
                    if e.response_type & 0x80 == 0
                        && !pre_marker
                        && self.panel_mapped
                        && e.event == self.panel.window
                        && e.detail == 1
                        && self.sources.physical_pointer(e.sourceid) =>
                {
                    inputs.push(UiInput::PanelClick(e.event_x >> 16, e.event_y >> 16));
                }
                Event::XinputButtonPress(e)
                    if e.response_type & 0x80 == 0
                        && !pre_marker
                        && e.event == self.pill.window
                        && e.detail == 3
                        && self.sources.physical_pointer(e.sourceid) =>
                {
                    inputs.push(UiInput::TogglePanel);
                }
                Event::XinputButtonPress(e)
                    if e.response_type & 0x80 == 0
                        && e.event == self.pill.window
                        && e.detail == 1 =>
                {
                    let physical = self.sources.physical_pointer(e.sourceid);
                    if physical {
                        inputs.push(UiInput::Press(e.root_x >> 16, e.root_y >> 16));
                    }
                    inputs.push(UiInput::RootClick {
                        source: if physical {
                            InputSource::Physical
                        } else {
                            InputSource::Synthetic
                        },
                        // XI2 positions are signed 16.16 fixed point.
                        local: (e.event_x >> 16, e.event_y >> 16),
                        root: (e.root_x >> 16, e.root_y >> 16),
                        time: e.time,
                        predates: pre_marker,
                    });
                }
                Event::KeyPress(e) if e.event == self.pill.window && self.target.is_some() => {
                    if e.state
                        .intersects(KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4)
                    {
                        continue;
                    }
                    let sym = keyboard::editor_symbol(&self.conn, e.detail, e.state, self.xkb)?;
                    match sym {
                        keyboard::RETURN | 0xff8d => inputs.push(UiInput::Enter),
                        keyboard::BACKSPACE => inputs.push(UiInput::Backspace),
                        keyboard::ESCAPE => inputs.push(UiInput::Escape),
                        _ => {
                            if let Some(ch) = keyboard::symbol_char(sym) {
                                inputs.push(UiInput::Text(ch.to_string()));
                            }
                        }
                    }
                }
                Event::FocusOut(e)
                    if e.event == self.pill.window
                        && e.mode == NotifyMode::NORMAL
                        && (self.target.is_some()
                            || (self.visible
                                && !pre_marker
                                && e.detail != NotifyDetail::POINTER))
                        && self.conn.get_input_focus()?.reply()?.focus != self.pill.window =>
                {
                    self.target = None;
                    inputs.push(UiInput::FocusLost);
                }
                Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                    self.monitors.get_mut().clear();
                    inputs.push(UiInput::Redraw);
                }
                Event::ConfigureNotify(e) if e.window == self.root => {
                    self.monitors.get_mut().clear();
                    if let Some(registration) = &self.registration {
                        registration.changed();
                    }
                    inputs.push(UiInput::Redraw);
                }
                // override_redirect surfaces bypass WM stacking policy. Only
                // respond to regular clients, never to our own ConfigureNotify.
                Event::MapNotify(e) if !e.override_redirect => restack = true,
                Event::ConfigureNotify(e) if !e.override_redirect => restack = true,
                Event::Error(e) => return Err(format!("{e:?}").into()),
                _ => {}
            }
        }
        frame.finish()?;
        if check_cm {
            if let Some(next) = &mut self.check_cm_at {
                *next = Instant::now() + Duration::from_secs(1);
            }
            let composited = self.composited()?;
            if composited != self.compositor {
                self.compositor = composited;
                if let Some(registration) = &self.registration {
                    registration.compositor(composited);
                }
                // No previous ARGB pixels, opaque fallback or stale hits
                // may show while the retained frame is being rebuilt.
                let mut blank = Frame::new(&self.conn, self.gc);
                for layer in [&self.canvas, &self.pill, &self.panel] {
                    for kind in [SK::INPUT, SK::BOUNDING] {
                        blank.pending.push(self.conn.shape_rectangles(
                            SO::SET,
                            kind,
                            ClipOrdering::UNSORTED,
                            layer.window,
                            0,
                            0,
                            &[],
                        )?);
                    }
                }
                blank.finish()?;
                self.reset = true;
                inputs.push(UiInput::Redraw);
            }
        }
        if restack {
            self.raise()?;
        }
        Ok(inputs)
    }
}

struct WorkArea {
    area: u32,
    current: u32,
    clients: u32,
    partial: u32,
    strut: u32,
    desktop: u32,
}

impl WorkArea {
    fn update(
        &self,
        c: &RustConnection,
        root: Window,
        workspace: Rect,
        displays: &mut [crate::desktop::MonitorInfo],
    ) -> XResult<()> {
        let read = |id, atom, offset, count| -> XResult<Vec<u32>> {
            let reply = c
                .get_property(false, id, atom, AtomEnum::CARDINAL, offset, count)?
                .reply()?;
            Ok(reply.value32().into_iter().flatten().collect())
        };
        let desktop = read(root, self.current, 0, 1)?
            .first()
            .copied()
            .unwrap_or_default();
        let area = read(root, self.area, desktop.saturating_mul(4), 4)?;
        let fallback = match area.as_slice() {
            &[x, y, width, height] => Some(Rect {
                x: x as i32,
                y: y as i32,
                width,
                height,
            }),
            _ => None,
        };
        // Batch the client queries. A dock can disappear while we read it.
        let clients = c
            .get_property(false, root, self.clients, AtomEnum::WINDOW, 0, u32::MAX)?
            .reply()?;
        let mut requests = Vec::new();
        for client in clients.value32().into_iter().flatten() {
            requests.push((
                client,
                c.get_property(false, client, self.partial, AtomEnum::CARDINAL, 0, 12)?,
                c.get_property(false, client, self.strut, AtomEnum::CARDINAL, 0, 4)?,
            ));
        }
        let mut docks = Vec::new();
        for (client, partial, legacy) in requests {
            let Ok(reply) = partial.reply() else { continue };
            let values = if reply.value_len == 12 {
                reply
            } else if let Ok(old) = legacy.reply()
                && old.value_len == 4
            {
                old
            } else {
                continue;
            };
            if let Ok(owner) = read(client, self.desktop, 0, 1)
                && owner
                    .first()
                    .is_some_and(|id| *id != desktop && *id != u32::MAX)
            {
                continue;
            }
            if let Some(values) = values.value32() {
                docks.push(values.collect::<Vec<_>>());
            }
        }
        for d in displays {
            d.work_area = usable(d.bounds, workspace, fallback, &docks);
        }
        Ok(())
    }
}

// EWMH strut endpoints are inclusive and relative to the entire root.
// A partial reservation on one output need not shorten its neighbour.
fn usable(bounds: Rect, root: Rect, global: Option<Rect>, docks: &[Vec<u32>]) -> Option<Rect> {
    let edges = |r: Rect| {
        [
            r.x,
            r.x.saturating_add_unsigned(r.width),
            r.y,
            r.y.saturating_add_unsigned(r.height),
        ]
    };
    let root = edges(root);
    let monitor = edges(bounds);
    let mut area = monitor;
    for edge in 0..4 {
        let mut limit = 0;
        let mut specified = false;
        for dock in docks {
            if dock[edge] == 0 {
                continue;
            }
            specified = true;
            let axis = if edge < 2 { 2 } else { 0 };
            let i = 4 + 2 * edge;
            if dock.len() == 4
                || (i64::from(dock[i]) < i64::from(monitor[axis + 1])
                    && i64::from(dock[i + 1]) >= i64::from(monitor[axis]))
            {
                limit = limit.max(dock[edge]);
            }
        }
        let near = edge % 2 == 0;
        let cutoff = if !specified {
            global.map(edges).unwrap_or(monitor)[edge]
        } else if near {
            root[edge].saturating_add_unsigned(limit)
        } else {
            root[edge].saturating_sub_unsigned(limit)
        };
        area[edge] = if near {
            area[edge].max(cutoff)
        } else {
            area[edge].min(cutoff)
        };
    }
    let [x, right, y, bottom] = area;
    (right > x && bottom > y && (global.is_some() || !docks.is_empty())).then(|| Rect {
        x,
        y,
        width: right.abs_diff(x),
        height: bottom.abs_diff(y),
    })
}

fn xft_scale(resources: &[u8]) -> Option<f32> {
    let mut values = std::str::from_utf8(resources)
        .ok()?
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            (name.trim() == "Xft.dpi").then_some(value.trim())
        });
    let dpi = values.next()?.parse::<f32>().ok()?;
    if values.next().is_some() || !dpi.is_finite() || dpi <= 0.0 {
        return None;
    }
    Some((dpi / 96.0).clamp(1.0, 3.0))
}

fn opaque_regions(pixels: &Pixmap) -> Vec<Rectangle> {
    let mut regions = Vec::new();
    let width = pixels.width() as usize;
    for (y, row) in pixels.data().chunks(width * 4).enumerate() {
        let mut x = 0;
        while x < width {
            if row[x * 4 + 3] < 128 {
                x += 1;
                continue;
            }
            let start = x;
            while x < width && row[x * 4 + 3] >= 128 {
                x += 1;
            }
            regions.push(Rectangle {
                x: start as i16,
                y: y as i16,
                width: (x - start) as u16,
                height: 1,
            });
        }
    }
    regions
}

impl Surfaces for Windows {
    fn poll_interval(&self) -> Option<Duration> {
        None
    }

    fn waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let tx = self.wake_tx.clone();
        Some(Arc::new(move || {
            // A full socket already guarantees a wake.
            let _ = (&*tx).write(&[1]);
        }))
    }

    fn wait(&mut self, mut timeout: Option<Duration>) -> ResultOf<()> {
        // Checked requests can move events from the fd into x11rb's queue.
        if self.queued.is_empty()
            && let Some(event) = self.conn.poll_for_event().map_err(backend)?
        {
            self.queued.push_back(event);
        }
        if !self.queued.is_empty() {
            return Ok(());
        }
        if let Some(at) = self.check_cm_at {
            let remaining = at.saturating_duration_since(Instant::now());
            timeout = Some(timeout.map_or(remaining, |t| remaining.min(t)));
        }
        let ms = timeout.map_or(-1, |d| {
            d.as_nanos().div_ceil(1_000_000).min(c_int::MAX as u128) as c_int
        });
        const POLLIN: c_short = 1;
        let mut fds = [self.conn.stream().as_raw_fd(), self.wake_rx.as_raw_fd()].map(|fd| PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        });
        // SAFETY: both descriptors remain open and poll writes only to this array.
        if unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, ms) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(backend(e));
            }
        }
        if fds[1].revents & POLLIN != 0 {
            let mut buf = [0; 1024];
            loop {
                match self.wake_rx.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => (),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(backend(e)),
                }
            }
        }
        Ok(())
    }

    fn set_visibility_hook(&mut self, hook: HideHook) -> Result<(), OverlayError> {
        self.registration = Some(HudRegistration::new(
            self.screen,
            self.root,
            self.canvas.window,
            self.pill.window,
            Some(self.panel.window),
            self.compositor,
            hook,
        ));
        Ok(())
    }

    fn presentation_time(&mut self) -> Result<Option<u32>, OverlayError> {
        self.timestamp().map(Some).map_err(backend)
    }

    fn confirm_pill_visible(&mut self) -> ResultOf<()> {
        let attributes = self
            .conn
            .get_window_attributes(self.pill.window)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        if attributes.map_state != x11rb::protocol::xproto::MapState::VIEWABLE {
            return Err(OverlayError::sharing_unavailable());
        }
        Ok(())
    }

    fn review_scroll_hit(&mut self, hit: Option<(u64, Rect)>) {
        self.review_viewport = hit.map(|(_, rect)| rect);
    }

    fn capture_strategy(&self) -> Result<CaptureStrategy, OverlayError> {
        // A newly started compositor must have reached the capture registry.
        // A recently exited one must still pass a fresh ownership check.
        if self.registration.is_some()
            && self.compositor
            && self.can_reconstruct
            && self.composited().map_err(backend)?
        {
            Ok(CaptureStrategy::Reconstruct)
        } else {
            Ok(CaptureStrategy::Hide)
        }
    }

    fn pointer_position(&self) -> Result<Option<(i32, i32)>, OverlayError> {
        let p = self
            .conn
            .query_pointer(self.root)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        Ok(p.same_screen.then_some((p.root_x.into(), p.root_y.into())))
    }

    fn supports_partial_canvas_updates(&self) -> bool {
        self.compositor
    }

    fn supports_transient_canvas(&self) -> bool {
        true
    }

    fn take_canvas_reset(&mut self) -> bool {
        self.reset
    }

    fn ui_scale(&self, _display: &crate::desktop::MonitorInfo) -> Result<f32, OverlayError> {
        if let Ok(cookie) = self.conn.get_property(
            false,
            self.root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            0,
            65_536,
        ) && let Ok(reply) = cookie.reply()
            && reply.format == 8
            && reply.bytes_after == 0
            && let Some(scale) = xft_scale(&reply.value)
        {
            return Ok(scale);
        }
        Ok(1.0)
    }

    fn displays(&self) -> Result<Vec<crate::desktop::MonitorInfo>, OverlayError> {
        if self.monitors.borrow().is_empty() {
            let mut displays = self.enumerate()?;
            self.work
                .update(&self.conn, self.root, self.workspace()?, &mut displays)
                .map_err(backend)?;
            *self.monitors.borrow_mut() = displays;
        }
        Ok(self.monitors.borrow().clone())
    }

    fn workspace(&self) -> Result<Rect, OverlayError> {
        let geom = self
            .conn
            .get_geometry(self.root)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        Ok(Rect {
            x: 0,
            y: 0,
            width: geom.width.into(),
            height: geom.height.into(),
        })
    }
    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> Result<(), OverlayError> {
        self.commit_frame(
            DrawUpdate {
                canvas,
                pill,
                panel: None,
                panel_dirty: false,
                workspace,
                pill_bounds,
                damage: None,
                pill_dirty: true,
                pill_damage: None,
                dock_id: "",
                face: super::FaceKind::Pill,
                pill_input: None,
                panel_input: None,
            },
            false,
        )
    }
    fn draw_update(&mut self, update: DrawUpdate<'_>) -> Result<(), OverlayError> {
        self.commit_frame(update, true)
    }
    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        self.show(visible).map_err(backend)
    }
    fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        self.editing(editing).map_err(backend)
    }
    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        self.inputs().map_err(backend)
    }
}

impl Windows {
    fn enumerate(&self) -> Result<Vec<crate::desktop::MonitorInfo>, OverlayError> {
        if let Ok(cookie) = self.conn.randr_get_monitors(self.root, true)
            && let Ok(reply) = cookie.reply()
            && !reply.monitors.is_empty()
        {
            return reply
                .monitors
                .into_iter()
                .map(|m| {
                    let name = self
                        .conn
                        .get_atom_name(m.name)
                        .map_err(backend)?
                        .reply()
                        .map_err(backend)?
                        .name;
                    Ok(crate::desktop::MonitorInfo {
                        id: String::from_utf8_lossy(&name).into_owned(),
                        bounds: Rect {
                            x: m.x.into(),
                            y: m.y.into(),
                            width: m.width.into(),
                            height: m.height.into(),
                        },
                        scale_factor: 1.0,
                        primary: m.primary,
                        work_area: None,
                    })
                })
                .collect();
        }
        Ok(vec![crate::desktop::MonitorInfo {
            id: self.root.to_string(),
            bounds: self.workspace()?,
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
    }

    fn commit_frame(
        &mut self,
        update: DrawUpdate<'_>,
        update_input: bool,
    ) -> Result<(), OverlayError> {
        let next = if update_input {
            InputMask::Exact(update.pill_input)
        } else {
            InputMask::Bounding
        };
        let panel_mask = InputMask::Exact(update.panel_input);
        let pill_changed = self.reset
            || next != self.input_mask
            || self.face != update.face
            || self
                .pill
                .backing
                .as_ref()
                .is_none_or(|b| b.bounds != update.pill_bounds)
            || !update_input;
        let panel_changed = self.reset
            || panel_mask != self.panel_mask
            || update.panel.is_some() != self.panel_mapped
            || update.panel_dirty
                && self.panel.backing.as_ref().map(|b| b.bounds) != update.panel.map(|(_, r)| r);
        let mut frame = Frame::new(&self.conn, self.gc);
        if self.visible {
            for (window, changed) in [
                (self.pill.window, pill_changed),
                (self.panel.window, panel_changed),
            ] {
                if changed {
                    frame.pending.push(
                        InputMask::Exact(None)
                            .apply(&self.conn, window)
                            .map_err(backend)?,
                    );
                }
            }
        }
        if let Some(canvas) = update.canvas {
            frame
                .draw(
                    &mut self.canvas,
                    canvas,
                    update.workspace,
                    update.damage,
                    !self.compositor,
                )
                .map_err(backend)?;
        }
        if update.pill_dirty || self.reset {
            // Only the orb pulses. Its pixels never change the outer shape.
            let orb = update.pill_damage.filter(|_| {
                self.pill
                    .backing
                    .as_ref()
                    .is_some_and(|b| b.bounds == update.pill_bounds)
            });
            frame
                .draw(
                    &mut self.pill,
                    update.pill,
                    update.pill_bounds,
                    orb.as_ref().map(std::slice::from_ref),
                    !self.compositor,
                )
                .map_err(backend)?;
        }
        if self.visible && pill_changed {
            frame
                .pending
                .push(next.apply(&self.conn, self.pill.window).map_err(backend)?);
        }
        let panel = self.panel.window;
        if let Some((pixels, bounds)) = update.panel {
            if update.panel_dirty || !self.panel_mapped || self.reset {
                frame
                    .draw(&mut self.panel, pixels, bounds, None, !self.compositor)
                    .map_err(backend)?;
                if self.visible && !self.panel_mapped {
                    frame
                        .pending
                        .push(self.conn.map_window(panel).map_err(backend)?);
                    frame.pending.push(
                        self.conn
                            .configure_window(
                                panel,
                                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                            )
                            .map_err(backend)?,
                    );
                }
            }
            if self.visible && panel_changed {
                frame
                    .pending
                    .push(panel_mask.apply(&self.conn, panel).map_err(backend)?);
            }
        } else if self.panel_mapped {
            frame
                .pending
                .push(self.conn.unmap_window(panel).map_err(backend)?);
        }
        frame.finish().map_err(backend)?;
        self.reset = false;
        self.face = update.face;
        self.input_mask = next;
        self.panel_mask = panel_mask;
        self.panel_open = update.panel.is_some();
        self.panel_mapped = self.visible && self.panel_open;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xft_dpi_must_be_unambiguous_and_finite() {
        assert_eq!(xft_scale(b"! Xft.dpi: 300\nXft.dpi:\t144.0\n"), Some(1.5));
        assert_eq!(xft_scale(b"Xft.dpi: 480"), Some(3.0));
        for invalid in [
            "OtherXft.dpi: 192",
            "Xft.dpi: 192\nXft.dpi: 144",
            "Xft.dpi: -1",
            "Xft.dpi: nan",
            "Xft.dpi: inf",
        ] {
            assert_eq!(xft_scale(invalid.as_bytes()), None);
        }
    }

    #[test]
    fn top_dock_reserves_only_its_own_monitor() {
        let root = Rect {
            x: 0,
            y: 0,
            width: 3200,
            height: 1080,
        };
        let global = Some(Rect {
            y: 32,
            height: 1048,
            ..root
        });
        let left = Rect {
            width: 1920,
            ..root
        };
        let right = Rect {
            x: 1920,
            width: 1280,
            ..root
        };
        let docks = [vec![0, 0, 32, 0, 0, 0, 0, 0, 0, 1919, 0, 0]];
        assert_eq!(
            usable(left, root, global, &docks),
            Some(Rect {
                y: 32,
                height: 1048,
                ..left
            })
        );
        assert_eq!(usable(right, root, global, &docks), Some(right));
        assert_eq!(
            usable(right, root, global, &[]),
            Some(Rect {
                y: 32,
                height: 1048,
                ..right
            })
        );
    }

    // Always isolate XTest input, root properties and the CM selection.
    fn isolated(test: &str) -> XResult<bool> {
        const CHILD: &str = "DESKDIVE_XVFB_SURFACE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let (_display_lock, mut xvfb) = crate::xvfb::command("152")?;
            let status = xvfb
                .arg(std::env::current_exe()?)
                .arg("--exact")
                .arg(format!("overlay::x11::tests::{test}"))
                .env(CHILD, "1")
                .status();
            if matches!(&status, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                eprintln!("Skipping X11 surface test because xvfb-run is unavailable.");
                return Ok(false);
            }
            assert!(status?.success());
            return Ok(false);
        }
        Ok(true)
    }

    #[tokio::test]
    async fn isolated_xvfb_frame_tap_ack_matches_displayed_pixels() -> XResult<()> {
        if !isolated("isolated_xvfb_frame_tap_ack_matches_displayed_pixels")? {
            return Ok(());
        }
        let (conn, screen) = x11rb::connect(None)?;
        let root = &conn.setup().roots[screen];
        let options = HudOptions {
            style: crate::config::HudStyle::Pill,
            scale: Some(1.),
            ..Default::default()
        };
        let hud = NativeOverlay::with_options(options)?;
        let has_badge = || -> XResult<bool> {
            let image = Image::get(&conn, root.root, 0, 0, root.width_in_pixels, 80)?.0;
            Ok((0..80).any(|y| {
                (0..root.width_in_pixels).any(|x| image.get_pixel(x, y) & 0xffffff == 0xffd394)
            }))
        };
        hud.set_frame_tap(FrameTapState::Sharing).await?;
        assert!(has_badge()?);
        hud.set_frame_tap(FrameTapState::Revoked).await?;
        assert!(!has_badge()?);
        Ok(())
    }

    #[test]
    fn isolated_xvfb_damage_and_exposure() -> XResult<()> {
        if !isolated("isolated_xvfb_damage_and_exposure")? {
            return Ok(());
        }
        let mut hud = Windows::new()?;
        hud.set_visibility_hook(std::sync::Arc::new(|_| Ok(())))?;
        let conn = hud.conn.clone();
        let window = hud.canvas.window;
        let shape = |kind| -> XResult<_> {
            Ok(conn.shape_get_rectangles(window, kind)?.reply()?.rectangles)
        };
        let pixel = |drawable, x, y| -> XResult<u32> {
            Ok(Image::get(&*conn, drawable, x, y, 1, 1)?.0.get_pixel(0, 0))
        };
        let workspace = Rect {
            x: 20,
            y: 10,
            width: 32,
            height: 24,
        };
        let pill_bounds = Rect { x: 80, ..workspace };
        let mut canvas = Pixmap::new(32, 24).unwrap();
        let mut pill = canvas.clone();
        pill.fill(tiny_skia::Color::WHITE);
        pill.data_mut()[..4].fill(0);
        hud.draw(Some(&canvas), &pill, workspace, pill_bounds)?;
        hud.set_visible(true)?;
        hud.poll()?;
        // Even direct XSendEvent delivery cannot stand in for an XI2 press.
        let press = x11rb::protocol::xproto::ButtonPressEvent {
            response_type: x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
            event: hud.pill.window,
            root: hud.root,
            time: 42,
            detail: 1,
            ..Default::default()
        };
        conn.send_event(false, press.event, EventMask::NO_EVENT, press)?
            .check()?;
        assert!(
            hud.poll()?
                .iter()
                .all(|i| !matches!(i, UiInput::RootClick { .. }))
        );

        // Exercise the real XI2 queue on both sides of the presentation barrier.
        use x11rb::protocol::{xproto, xtest::ConnectionExt as _};
        conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, hud.root, 84, 14, 0)?
            .check()?;
        let root = hud.root;
        let click = || -> XResult<()> {
            for kind in [xproto::BUTTON_PRESS_EVENT, xproto::BUTTON_RELEASE_EVENT] {
                conn.xtest_fake_input(kind, 1, 0, root, 0, 0, 0)?.check()?;
            }
            Ok(())
        };
        click()?;
        hud.timestamp()?;
        click()?;
        let batch = hud.poll()?;
        assert!(batch.iter().any(|i| matches!(i, UiInput::Motion(84, 14))));
        assert!(
            !batch
                .iter()
                .any(|i| matches!(i, UiInput::Press(..) | UiInput::Release(..)))
        );
        let order: Vec<_> = batch
            .into_iter()
            .filter_map(|input| match input {
                UiInput::RootClick {
                    predates,
                    source,
                    local,
                    ..
                } => Some((predates, source, local)),
                _ => None,
            })
            .collect();
        assert_eq!(
            order,
            [
                (true, InputSource::Synthetic, (4, 4)),
                (false, InputSource::Synthetic, (4, 4))
            ]
        );
        assert_eq!(hud.capture_strategy()?, CaptureStrategy::Hide);
        assert!(hud.supports_transient_canvas());
        assert!(!hud.supports_partial_canvas_updates());
        assert!(shape(SK::INPUT)?.is_empty());
        assert!(shape(SK::BOUNDING)?.is_empty());

        conn.change_property8(
            PropMode::REPLACE,
            hud.root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            b"Xft.dpi: 192\n",
        )?
        .check()?;
        let displays = hud.displays()?;
        assert_eq!(hud.ui_scale(&displays[0])?, 2.0);
        conn.set_selection_owner(window, hud.cm, x11rb::CURRENT_TIME)?
            .check()?;
        // Do not reconstruct until the registry knows the compositor started.
        assert_eq!(hud.capture_strategy()?, CaptureStrategy::Hide);
        hud.poll()?;
        assert!(hud.supports_transient_canvas());
        assert_eq!(hud.capture_strategy()?, CaptureStrategy::Reconstruct);
        assert!(shape(SK::INPUT)?.is_empty());
        assert!(shape(SK::BOUNDING)?.is_empty());
        assert!(hud.take_canvas_reset());

        canvas.fill(tiny_skia::Color::from_rgba8(11, 22, 33, 255));
        hud.draw(Some(&canvas), &pill, workspace, pill_bounds)?;
        assert!(!shape(SK::BOUNDING)?.is_empty());
        let backing = hud.canvas.backing.as_ref().unwrap().id.pixmap();
        // Paint the entire client buffer a different color to catch a full
        // upload, and put a distinct pixel on the last row to check stride.
        canvas.fill(tiny_skia::Color::WHITE);
        canvas.data_mut()[32 * 24 * 4 - 4..].copy_from_slice(&[77, 88, 99, 255]);
        pill.fill(tiny_skia::Color::BLACK);
        hud.draw_update(DrawUpdate {
            canvas: Some(&canvas),
            pill: &pill,
            panel: None,
            panel_dirty: false,
            workspace,
            pill_bounds,
            pill_dirty: false,
            pill_damage: None,
            dock_id: "",
            face: super::FaceKind::Pill,
            pill_input: None,
            panel_input: None,
            damage: Some(&[
                Rect {
                    x: -2,
                    y: 0,
                    width: 4,
                    height: 2,
                },
                Rect {
                    x: 30,
                    y: 21,
                    width: 6,
                    height: 8,
                },
            ]),
        })?;
        assert_eq!(hud.canvas.backing.as_ref().unwrap().id.pixmap(), backing);
        assert_eq!(pixel(hud.pill.window, 3, 2)?, 0xffffffff);
        for drawable in [backing, window] {
            assert_eq!(pixel(drawable, 1, 1)?, 0xffffffff);
            assert_eq!(pixel(drawable, 2, 1)?, 0xff0b1621);
            assert_eq!(pixel(drawable, 29, 21)?, 0xff0b1621);
            assert_eq!(pixel(drawable, 31, 23)?, 0xff4d5863);
        }

        // The new client buffer has opaque corners. An orb-only repaint must
        // preserve both the original bounding shape and surrounding colors.
        hud.draw_update(DrawUpdate {
            canvas: None,
            damage: None,
            pill: &pill,
            panel: None,
            panel_dirty: false,
            workspace,
            pill_bounds,
            pill_dirty: true,
            dock_id: "",
            face: super::FaceKind::Pill,
            pill_input: None,
            panel_input: None,
            pill_damage: Some(Rect {
                x: 3,
                y: 2,
                width: 2,
                height: 2,
            }),
        })?;
        assert_eq!(pixel(hud.pill.window, 3, 2)?, 0xff000000);
        assert_eq!(pixel(hud.pill.window, 5, 2)?, 0xffffffff);
        let corners = conn
            .shape_get_rectangles(hud.pill.window, SK::BOUNDING)?
            .reply()?;
        assert!(corners.rectangles.iter().any(|r| (r.x, r.y) == (0, 0)));

        // Disable automatic background restoration and force a real Expose.
        // Only the event handler can put the damaged pixel back.
        hud.poll()?;
        conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().background_pixel(0),
        )?
        .check()?;
        conn.clear_area(false, window, 1, 1, 1, 1)?.check()?;
        conn.clear_area(true, window, 31, 23, 1, 1)?.check()?;
        assert_eq!(pixel(window, 31, 23)?, 0);
        hud.poll()?;
        assert_eq!(pixel(window, 31, 23)?, 0xff4d5863);
        assert_eq!(pixel(window, 1, 1)?, 0);

        conn.set_selection_owner(x11rb::NONE, hud.cm, x11rb::CURRENT_TIME)?
            .check()?;
        assert_eq!(hud.capture_strategy()?, CaptureStrategy::Hide);
        hud.poll()?;
        assert!(hud.supports_transient_canvas());
        assert!(!hud.supports_partial_canvas_updates());
        assert!(shape(SK::BOUNDING)?.is_empty());
        let mut smaller = Pixmap::new(16, 24).unwrap();
        smaller.data_mut()[..8].copy_from_slice(&[128, 0, 0, 128, 0, 0, 0, 127]);
        hud.draw(
            Some(&smaller),
            &pill,
            Rect {
                width: 16,
                ..workspace
            },
            pill_bounds,
        )?;
        assert!(conn.get_geometry(backing)?.reply().is_err());
        assert!(shape(SK::INPUT)?.is_empty());
        assert_eq!(pixel(window, 0, 0)?, 0xffff0000);
        let opaque = shape(SK::BOUNDING)?;
        assert_eq!(opaque.len(), 1);
        assert_eq!((opaque[0].width, opaque[0].height), (1, 1));

        let pill_id = hud.pill.window;
        let input = || -> XResult<_> {
            Ok(conn
                .shape_get_rectangles(pill_id, SK::INPUT)?
                .reply()?
                .rectangles
                .into_iter()
                .map(|r| (r.x, r.y, r.width, r.height))
                .collect::<Vec<_>>())
        };
        assert!(!input()?.is_empty());
        hud.draw(
            None,
            &smaller,
            workspace,
            Rect {
                width: 16,
                ..pill_bounds
            },
        )?;
        assert_eq!(input()?, [(0, 0, 1, 1)]);
        hud.set_visible(false)?;
        assert!(input()?.is_empty());
        hud.draw(None, &pill, workspace, pill_bounds)?;
        assert!(input()?.is_empty());
        hud.set_visible(true)?;
        assert_eq!(input()?, [(0, 0, 32, 24)]);
        Ok(())
    }

    #[test]
    fn isolated_xvfb_wake_drag_and_panel() -> XResult<()> {
        use x11rb::protocol::{xproto, xtest::ConnectionExt as _};
        if !isolated("isolated_xvfb_wake_drag_and_panel")? {
            return Ok(());
        }
        let mut hud = Windows::new()?;
        let conn = hud.conn.clone();
        let root = hud.root;
        assert_eq!(hud.poll_interval(), None);
        hud.poll()?;
        let wake = hud.waker().unwrap();
        let start = Instant::now();
        let producer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            wake();
        });
        hud.wait(Some(Duration::from_secs(2)))?;
        assert!(start.elapsed() < Duration::from_secs(1));
        producer.join().unwrap();
        let workspace = hud.workspace()?;
        let pill_bounds = Rect {
            x: 80,
            y: 10,
            width: 32,
            height: 24,
        };
        let mut pill = Pixmap::new(32, 24).unwrap();
        pill.fill(tiny_skia::Color::WHITE);
        let pill_id = hud.pill.window;
        let input = || -> XResult<_> {
            Ok(conn
                .shape_get_rectangles(pill_id, SK::INPUT)?
                .reply()?
                .rectangles)
        };
        hud.draw(None, &pill, workspace, pill_bounds)?;
        hud.set_visible(true)?;
        hud.draw_update(DrawUpdate {
            canvas: None,
            pill: &pill,
            panel: None,
            panel_dirty: false,
            workspace,
            pill_bounds,
            damage: None,
            pill_dirty: true,
            pill_damage: None,
            dock_id: "",
            face: super::FaceKind::Pill,
            pill_input: None,
            panel_input: None,
        })?;
        assert!(input()?.is_empty());
        let face = |face| DrawUpdate {
            canvas: None,
            pill: &pill,
            panel: None,
            panel_dirty: false,
            workspace,
            pill_bounds,
            damage: None,
            pill_dirty: false,
            pill_damage: None,
            dock_id: "",
            face,
            pill_input: Some(super::InputShape {
                rect: Rect {
                    x: 2,
                    y: 3,
                    width: 6,
                    height: 7,
                },
                radius_px: 0,
            }),
            panel_input: None,
        };
        hud.draw_update(face(FaceKind::Pill))?;
        hud.set_visible(false)?;
        hud.set_visible(true)?;
        assert!(matches!(
            input()?.as_slice(),
            [Rectangle {
                x: 2,
                y: 3,
                width: 6,
                height: 7
            }]
        ));

        conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 84, 14, 0)?
            .check()?;
        for kind in [xproto::BUTTON_PRESS_EVENT, xproto::BUTTON_RELEASE_EVENT] {
            conn.xtest_fake_input(kind, 3, 0, root, 0, 0, 0)?.check()?;
        }
        conn.xtest_fake_input(xproto::BUTTON_PRESS_EVENT, 1, 0, root, 0, 0, 0)?
            .check()?;
        conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 125, 13, 0)?
            .check()?;
        conn.xtest_fake_input(xproto::BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0)?
            .check()?;
        // Synthetic XTEST clicks must never open Quick Panel or drive companion drag.
        let synthetic = hud.poll()?;
        assert!(!synthetic.iter().any(|i| matches!(
            i,
            UiInput::TogglePanel
                | UiInput::Press(..)
                | UiInput::Release(..)
                | UiInput::PanelClick(..)
        )));
        assert!(synthetic.iter().any(|i| matches!(
            i,
            UiInput::RootClick {
                source: InputSource::Synthetic,
                ..
            }
        )));

        let xtest_pointer = conn
            .xinput_xi_query_device(Device::ALL)?
            .reply()?
            .infos
            .into_iter()
            .find(|d| d.name.ends_with(b" XTEST pointer"))
            .expect("XTEST pointer")
            .deviceid;
        hud.sources.allow_source_for_test(xtest_pointer);

        conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 84, 14, 0)?
            .check()?;
        for kind in [xproto::BUTTON_PRESS_EVENT, xproto::BUTTON_RELEASE_EVENT] {
            conn.xtest_fake_input(kind, 3, 0, root, 0, 0, 0)?.check()?;
        }
        conn.xtest_fake_input(xproto::BUTTON_PRESS_EVENT, 1, 0, root, 0, 0, 0)?
            .check()?;
        conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 125, 13, 0)?
            .check()?;
        conn.xtest_fake_input(xproto::BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0)?
            .check()?;
        let drag = hud.poll()?;
        assert!(drag.iter().any(|i| matches!(i, UiInput::TogglePanel)));
        assert!(drag.iter().any(|i| matches!(i, UiInput::Press(..))));
        assert!(drag.iter().any(|i| matches!(i, UiInput::Motion(125, 13))));
        assert!(drag.iter().any(|i| matches!(i, UiInput::Release(125, 13))));
        assert!(drag.iter().any(|i| matches!(i, UiInput::Leave)));

        hud.draw_update(face(FaceKind::Trusted))?;
        let wheel = |x| -> XResult<()> {
            conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, x, 14, 0)?
                .check()?;
            for kind in [xproto::BUTTON_PRESS_EVENT, xproto::BUTTON_RELEASE_EVENT] {
                conn.xtest_fake_input(kind, 5, 0, root, 0, 0, 0)?.check()?;
            }
            Ok(())
        };
        wheel(84)?; // Before the new card's presentation marker.
        hud.presentation_time()?;
        hud.review_scroll_hit(Some((
            31,
            Rect {
                x: 4,
                y: 4,
                width: 2,
                height: 2,
            },
        )));
        wheel(84)?;
        wheel(86)?; // Still inside the face, just outside the detail viewport.
        let rows: Vec<_> = hud
            .poll()?
            .into_iter()
            .filter_map(|event| match event {
                UiInput::CardScroll(rows) => Some(rows),
                _ => None,
            })
            .collect();
        assert_eq!(rows, [1]);
        hud.review_scroll_hit(None);

        let panel_bounds = Rect {
            x: 130,
            ..pill_bounds
        };
        let click = || -> XResult<()> {
            for kind in [xproto::BUTTON_PRESS_EVENT, xproto::BUTTON_RELEASE_EVENT] {
                conn.xtest_fake_input(kind, 1, 0, root, 0, 0, 0)?.check()?;
            }
            Ok(())
        };
        hud.draw_update(DrawUpdate {
            canvas: None,
            damage: None,
            pill: &pill,
            pill_dirty: false,
            pill_damage: None,
            workspace,
            pill_bounds,
            panel: Some((&pill, panel_bounds)),
            panel_dirty: true,
            dock_id: "",
            face: super::FaceKind::Pill,
            pill_input: None,
            panel_input: Some(InputShape {
                rect: Rect {
                    x: 0,
                    y: 0,
                    ..pill_bounds
                },
                radius_px: 8,
            }),
        })?;
        for name in [PILL_ATOM, PANEL_ATOM] {
            let atom = conn.intern_atom(true, name)?.reply()?.atom;
            let tag = conn
                .get_property(false, hud.panel.window, atom, AtomEnum::CARDINAL, 0, 1)?
                .reply()?;
            assert_eq!(tag.value32().and_then(|mut v| v.next()), Some(1));
        }
        // An unchanged panel retains its position even if the next frame
        // carries different bounds.
        hud.draw_update(DrawUpdate {
            canvas: None,
            damage: None,
            pill: &pill,
            pill_dirty: false,
            pill_damage: None,
            workspace,
            pill_bounds,
            panel: Some((&pill, pill_bounds)),
            panel_dirty: false,
            dock_id: "",
            face: super::FaceKind::Pill,
            pill_input: None,
            panel_input: Some(InputShape {
                rect: Rect {
                    x: 0,
                    y: 0,
                    ..pill_bounds
                },
                radius_px: 8,
            }),
        })?;
        conn.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 135, 16, 0)?
            .check()?;
        click()?;
        let events = hud.poll()?;
        assert!(
            events
                .iter()
                .any(|i| matches!(i, UiInput::PanelClick(5, 6)))
        );
        assert!(
            !events
                .iter()
                .any(|i| matches!(i, UiInput::RootClick { .. }))
        );
        let regions = conn
            .shape_get_rectangles(hud.panel.window, SK::INPUT)?
            .reply()?
            .rectangles;
        assert!(!regions.iter().any(|r| (r.x, r.y) == (0, 0)));
        hud.set_visible(false)?;
        hud.set_visible(true)?;
        let remapped = conn
            .shape_get_rectangles(hud.panel.window, SK::INPUT)?
            .reply()?
            .rectangles;
        let coords = |r: &Rectangle| (r.x, r.y, r.width, r.height);
        assert!(regions.iter().map(coords).eq(remapped.iter().map(coords)));
        hud.draw(None, &pill, workspace, pill_bounds)?;
        click()?;
        assert!(
            !hud.poll()?
                .iter()
                .any(|i| matches!(i, UiInput::PanelClick(..)))
        );
        Ok(())
    }
}
