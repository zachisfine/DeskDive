//! X11 client identity, distinct from the window manager's frame and title.
use super::*;
use tiny_skia::IntRect;
use x11rb::protocol::xproto::{MapState, WindowClass};

pub(super) fn window_area(g: &xproto::GetGeometryReply) -> XResult<IntRect> {
    let border = u32::from(g.border_width);
    IntRect::from_xywh(
        g.x.into(),
        g.y.into(),
        u32::from(g.width) + 2 * border,
        u32::from(g.height) + 2 * border,
    )
    .ok_or_else(|| "window bounds".into())
}

pub(super) fn parse_class(reply: &xproto::GetPropertyReply) -> (Option<String>, Option<String>) {
    // Never turn a truncated identifier or lossy decode into a different app.
    if reply.type_ != u32::from(AtomEnum::STRING)
        || reply.format != 8
        || reply.bytes_after != 0
        || !reply.value.ends_with(&[0])
        || reply.value.iter().filter(|&&b| b == 0).count() != 2
        || std::str::from_utf8(&reply.value).is_err()
    {
        return (None, None);
    }
    let (instance, class) = focus::parse_x11_wm_class(&reply.value);
    if class.as_deref().is_none_or(|name| name.trim().is_empty()) {
        return (None, None);
    }
    (instance.filter(|name| !name.trim().is_empty()), class)
}

impl WindowQuery<'_> {
    pub(super) fn focus_id(&self) -> XResult<Option<Window>> {
        let c = self.conn;
        let mut id = c.get_input_focus()?.reply()?.focus;
        if id <= 1 || id == self.root {
            let atom = c.intern_atom(true, b"_NET_ACTIVE_WINDOW")?.reply()?.atom;
            if atom == x11rb::NONE {
                return Ok(None);
            }
            let reply = c
                .get_property(false, self.root, atom, AtomEnum::WINDOW, 0, 1)?
                .reply()?;
            id = reply
                .value32()
                .and_then(|mut ids| ids.next())
                .unwrap_or_default();
        }
        Ok((id > 1 && id != self.root).then_some(id))
    }

    pub(super) fn client_list(&self) -> Result<Option<Vec<Window>>, DesktopError> {
        let c = self.conn;
        let atom = c
            .intern_atom(true, b"_NET_CLIENT_LIST")
            .map_err(backend)?
            .reply()
            .map_err(backend)?
            .atom;
        if atom == x11rb::NONE {
            return Ok(None);
        }
        let reply = c
            .get_property(false, self.root, atom, AtomEnum::WINDOW, 0, u32::MAX)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        if reply.type_ == x11rb::NONE {
            return Ok(None);
        }
        if reply.type_ != u32::from(AtomEnum::WINDOW)
            || reply.format != 32
            || reply.bytes_after != 0
        {
            return Err(DesktopError::Unavailable(
                "Invalid X11 _NET_CLIENT_LIST".into(),
            ));
        }
        Ok(Some(reply.value32().into_iter().flatten().collect()))
    }

    pub(super) fn wm_class(&self, id: Window) -> XResult<(Option<String>, Option<String>)> {
        let reply = self
            .conn
            .get_property(false, id, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 4096)?
            .reply()?;
        Ok(parse_class(&reply))
    }

    pub(super) fn window_bounds(&self, id: Window) -> XResult<Rect> {
        let geom = self.conn.get_geometry(id)?;
        let pos = self.conn.translate_coordinates(id, self.root, 0, 0)?;
        let (geom, pos) = (geom.reply()?, pos.reply()?);
        if !pos.same_screen || geom.root != self.root {
            return Err("window on another X screen".into());
        }
        Ok(Rect {
            x: pos.dst_x.into(),
            y: pos.dst_y.into(),
            width: geom.width.into(),
            height: geom.height.into(),
        })
    }

    fn identity(&self, id: Window) -> XResult<WindowIdentity> {
        let (instance, class) = self.wm_class(id)?;
        Ok(self.client_identity(id, class.or(instance)))
    }

    pub(super) fn client_identity(&self, id: Window, app: Option<String>) -> WindowIdentity {
        let pid = || {
            let atom = self
                .conn
                .intern_atom(true, b"_NET_WM_PID")
                .ok()?
                .reply()
                .ok()?
                .atom;
            if atom == x11rb::NONE {
                return None;
            }
            let reply = self
                .conn
                .get_property(false, id, atom, AtomEnum::CARDINAL, 0, 1)
                .ok()?
                .reply()
                .ok()?;
            if reply.bytes_after != 0 || reply.type_ != u32::from(AtomEnum::CARDINAL) {
                return None;
            }
            reply.value32()?.next().filter(|p| *p != 0)
        };
        let process_id = pid();
        // Field 22 is process start time. The comm field can contain spaces and ')'.
        let lifetime = process_id.and_then(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()?
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(19)
                .map(str::to_owned)
        });
        WindowIdentity {
            id: id.to_string(),
            app,
            process_id,
            lifetime,
        }
    }
}

impl X11Desktop {
    // Translate the intended root pixel through the topmost child at each
    // level. A reparenting frame can sit between the root and the client.
    pub(super) fn hits(&self, expected: Window, (x, y): (i32, i32)) -> XResult<bool> {
        let (x, y) = (x.try_into()?, y.try_into()?);
        let mut current = self.root;
        loop {
            let pos = self
                .conn
                .translate_coordinates(self.root, current, x, y)?
                .reply()?;
            if !pos.same_screen || pos.child == x11rb::NONE {
                return Ok(false);
            }
            if pos.child == expected {
                return Ok(true);
            }
            current = pos.child;
        }
    }

    pub(super) fn check_target(&self, target: &TargetBinding) -> XResult<CheckResult> {
        use CheckResult::{Changed, Unavailable};
        let id = target.observation.observation_id.get();
        let Some(meta) = self
            .core
            .metadata()
            .into_iter()
            .find(|m| m.observation_id == id)
        else {
            return Ok(Unavailable);
        };
        // Owner numbers revisions. Bind its pin to the original monitor list
        // and reject a RandR change even if it reused every output name.
        if self.displays()? != meta.monitors
            || self
                .topology
                .lock()
                .unwrap()
                .since
                .is_some_and(|since| meta.captured_at < since)
        {
            return Ok(Changed);
        }
        let pin = &target.evidence;
        let Some(foreground) = &pin.foreground else {
            return Ok(Unavailable);
        };
        let expected: Window = foreground.id.parse()?;
        let windows = self.windows();
        let Some(mut focus) = windows.focus_id()? else {
            return Ok(Changed);
        };
        // Focus often belongs to a child widget. Check only its ancestors,
        // without enumerating clients, titles or accessibility properties.
        while focus != expected {
            focus = self.conn.query_tree(focus)?.reply()?.parent;
            if focus == self.root || focus == x11rb::NONE {
                return Ok(Changed);
            }
        }
        let attrs = self.conn.get_window_attributes(focus)?;
        let foreground = windows.identity(focus)?;
        if attrs.reply()?.map_state != MapState::VIEWABLE {
            return Ok(Changed);
        }
        let geometry = WindowGeometry {
            outer_bounds: windows.window_bounds(focus)?,
            visible_frame_bounds: None,
        };
        let mut hit = None;
        let sample = target.anchor.map(|anchor| viewport::ResolvedPoint {
            anchor,
            region: None,
        });
        if let Some(point) = &sample {
            let Some(original) = &pin.hit else {
                return Ok(Unavailable);
            };
            let (x, y) = point.anchor;
            let client = original.id.parse()?;
            if !meta.bounds.contains(x, y)
                || !meta.monitors.iter().any(|m| m.bounds.contains(x, y))
                || !self.hits(client, point.anchor)?
            {
                return Ok(Changed);
            }
            hit = Some(if client == focus {
                foreground.clone()
            } else {
                windows.identity(client)?
            });
        }
        let binding = self.binding();
        let live = SurfaceEvidence {
            binding: binding.reference,
            topology_revision: pin.topology_revision,
            layout_revision: pin.layout_revision,
            source_revision: self.source_revision(id),
            foreground: Some(foreground),
            geometry: Some(geometry),
            hit,
        };
        Ok(target.check(binding.kind, None, &live, sample.as_ref()))
    }

    pub(super) fn coverage(&self, source: Rect, excluded: &[String]) -> XResult<AppCoverage> {
        use AppCoverage::{Covered, Excluded, Uncertain};
        if excluded.is_empty() {
            return Ok(Covered);
        }
        let region = IntRect::from_xywh(source.x, source.y, source.width, source.height)
            .ok_or("source bounds")?;
        let c = &self.conn;
        let huds = ScreenKey::new(self.screen, self.root).huds();
        let children = c.query_tree(self.root)?.reply()?.children;
        // EWMH identifies reparented clients. The root stack also contains
        // unmanaged windows, including menus and override-redirect popups.
        let mut framed = Vec::new();
        let windows = self.windows();
        for client in windows.client_list()?.unwrap_or_default() {
            if children.contains(&client)
                || c.get_window_attributes(client)?.reply()?.map_state != MapState::VIEWABLE
            {
                continue;
            }
            let mut frame = client;
            while !children.contains(&frame) {
                frame = c.query_tree(frame)?.reply()?.parent;
                if frame == self.root || frame == x11rb::NONE {
                    return Ok(Uncertain);
                }
            }
            framed.push((frame, client));
        }
        let mut pending = Vec::new();
        for id in children {
            if !huds
                .windows
                .iter()
                .flat_map(HudWindows::surfaces)
                .any(|w| w == id)
            {
                pending.push((id, c.get_window_attributes(id)?, c.get_geometry(id)?));
            }
        }
        let mut result = Covered;
        for (id, attrs, geom) in pending {
            let attrs = attrs.reply()?;
            if attrs.class != WindowClass::INPUT_OUTPUT || attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let geom = geom.reply()?;
            if geom.root != self.root {
                return Ok(Uncertain);
            }
            if region.intersect(&window_area(&geom)?).is_none() {
                continue;
            }
            let clients = framed
                .iter()
                .filter_map(|&(frame, client)| (frame == id).then_some(client));
            let mut identified = false;
            for client in clients.chain([id]) {
                let (instance, class) = windows.wm_class(client)?;
                // A bare decoration frame may lack a class. Every client
                // inside it still needs its own identity.
                if class.is_none() {
                    if client != id || !identified {
                        result = Uncertain;
                    }
                    continue;
                }
                identified = true;
                if class
                    .iter()
                    .chain(&instance)
                    .any(|name| semantic::app_excluded(excluded, || Some(name)))
                {
                    return Ok(Excluded);
                }
            }
        }
        Ok(result)
    }
}
