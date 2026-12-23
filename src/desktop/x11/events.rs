use std::os::fd::{AsFd, OwnedFd};

use futures::stream;
use tokio::io::unix::AsyncFd;
use x11rb::protocol::{
    Event,
    xinput::{self, ConnectionExt as _, Device, DeviceType, EventMask, XIEventMask as Mask},
    xkb::{self, ConnectionExt as _},
};

use super::*;

pub(crate) const PILL_ATOM: &[u8] = b"_DESKDIVE_PILL";

/// Raw events carry a master deviceid and, from XI 2.1, the actual sourceid.
/// Only XTEST slave devices are synthetic. Unknown IDs count as human input.
pub struct XInputSources {
    synthetic: Vec<u16>,
    pointers: Vec<u16>,
    keyboards: Vec<u16>,
}

impl XInputSources {
    pub fn from_devices(devices: &[xinput::XIDeviceInfo]) -> Self {
        Self {
            keyboards: devices
                .iter()
                .filter(|d| d.enabled && d.type_ == DeviceType::SLAVE_KEYBOARD)
                .map(|d| d.deviceid)
                .collect(),
            pointers: devices
                .iter()
                .filter(|d| d.enabled && d.type_ == DeviceType::SLAVE_POINTER)
                .map(|d| d.deviceid)
                .collect(),
            synthetic: devices
                .iter()
                .filter(|d| {
                    (d.type_ == DeviceType::SLAVE_POINTER && d.name.ends_with(b" XTEST pointer"))
                        || (d.type_ == DeviceType::SLAVE_KEYBOARD
                            && d.name.ends_with(b" XTEST keyboard"))
                })
                .map(|d| d.deviceid)
                .collect(),
        }
    }

    pub fn classify(&self, sourceid: u16) -> InputSource {
        if self.synthetic.contains(&sourceid) {
            InputSource::Synthetic
        } else {
            InputSource::Physical
        }
    }

    // Unknown sources still cause takeover, but cannot authorize a review.
    pub fn physical_pointer(&self, sourceid: u16) -> bool {
        self.pointers.contains(&sourceid) && self.classify(sourceid) == InputSource::Physical
    }

    #[cfg(test)]
    pub(crate) fn allow_source_for_test(&mut self, sourceid: u16) {
        self.synthetic.retain(|&id| id != sourceid);
        if !self.pointers.contains(&sourceid) {
            self.pointers.push(sourceid);
        }
    }

    pub(crate) fn query(conn: &RustConnection) -> XResult<Self> {
        let version = conn.xinput_xi_query_version(2, 1)?.reply()?;
        if (version.major_version, version.minor_version) < (2, 1) {
            return Err("XI 2.1".into());
        }
        Self::devices(conn)
    }

    pub(crate) fn devices(conn: &RustConnection) -> XResult<Self> {
        Ok(Self::from_devices(
            &conn.xinput_xi_query_device(Device::ALL)?.reply()?.infos,
        ))
    }
}

#[derive(Default)]
struct Hotkeys {
    escape: u8,
    f8: Option<u8>,
    physical: PhysicalF8,
    // The matching up can arrive after a layout change or from a different
    // master. Only the original slave and keycode can end this hold.
    down: Option<(u16, u32)>,
}

impl Hotkeys {
    fn key(
        &mut self,
        sources: &XInputSources,
        e: &xinput::RawKeyPressEvent,
        pressed: bool,
    ) -> Option<InputKind> {
        let repeat = e.flags.contains(xinput::KeyEventFlags::KEY_REPEAT);
        let id = (e.sourceid, e.detail);
        let source = sources.classify(e.sourceid);
        if sources.keyboards.contains(&e.sourceid)
            && source == InputSource::Physical
            && (self.down == Some(id) || self.f8.map(u32::from) == Some(e.detail))
        {
            if !pressed && self.down != Some(id) {
                return None;
            }
            let edge = self.physical.edge(source, pressed, repeat)?;
            self.down = pressed.then_some(id);
            return Some(edge);
        }
        // Report activity and preserve XI provenance without collecting text.
        // Unknown devices can interrupt automation but cannot start a cue.
        if repeat {
            return None;
        }
        let key = if e.detail == u32::from(self.escape) {
            "Escape"
        } else {
            "Key"
        };
        Some(InputKind::Key {
            key: key.into(),
            pressed,
        })
    }
}

struct Subscription {
    conn: RustConnection,
    root: Window,
    sources: XInputSources,
    xkb: bool,
    layout: keyboard::LayoutState,
    keys: Hotkeys,
    pill_atom: u32,
}

impl Subscription {
    fn open() -> XResult<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let sources = XInputSources::query(&conn)?;
        let xkb = keyboard::enable_xkb(&conn);
        if xkb {
            let group = xkb::StatePart::GROUP_STATE;
            conn.xkb_select_events(
                xkb::ID::USE_CORE_KBD.into(),
                xkb::EventType::default(),
                xkb::EventType::NEW_KEYBOARD_NOTIFY | xkb::EventType::MAP_NOTIFY,
                xkb::MapPart::KEY_SYMS,
                xkb::MapPart::KEY_SYMS,
                &xkb::SelectEventsAux {
                    state_notify: Some(xkb::SelectEventsAuxStateNotify {
                        affect_state: group,
                        state_details: group,
                    }),
                    ..Default::default()
                },
            )?
            .check()?;
        }
        let layout = keyboard::LayoutState::read(&conn, xkb)?;
        let escape = layout.escape;
        let f8 = layout.f8;
        let pill_atom = conn.intern_atom(false, PILL_ATOM)?.reply()?.atom;
        conn.xinput_xi_select_events(
            root,
            &[
                EventMask {
                    deviceid: Device::ALL_MASTER.into(),
                    mask: vec![
                        Mask::RAW_MOTION
                            | Mask::RAW_BUTTON_PRESS
                            | Mask::RAW_BUTTON_RELEASE
                            | Mask::RAW_KEY_PRESS
                            | Mask::RAW_KEY_RELEASE,
                    ],
                },
                EventMask {
                    deviceid: Device::ALL.into(),
                    mask: vec![Mask::HIERARCHY],
                },
            ],
        )?
        .check()?;
        Ok(Self {
            conn,
            root,
            sources,
            xkb,
            layout,
            keys: Hotkeys {
                escape,
                f8,
                ..Default::default()
            },
            pill_atom,
        })
    }

    fn on_overlay(&self) -> XResult<bool> {
        let child = self.conn.query_pointer(self.root)?.reply()?.child;
        if child == x11rb::NONE {
            return Ok(false);
        }
        Ok(self
            .conn
            .get_property(false, child, self.pill_atom, AtomEnum::CARDINAL, 0, 1)?
            .reply()?
            .value32()
            .and_then(|mut values| values.next())
            == Some(1))
    }

    fn convert(&mut self, event: Event) -> XResult<Option<InputEvent>> {
        let pressed = matches!(
            &event,
            Event::XinputRawButtonPress(_) | Event::XinputRawKeyPress(_)
        );
        let (sourceid, server_ms, kind) = match event {
            Event::XinputHierarchy(_) => {
                self.sources = XInputSources::devices(&self.conn)?;
                return Ok(None);
            }
            Event::XinputRawKeyPress(e) | Event::XinputRawKeyRelease(e) => {
                let Some(kind) = self.keys.key(&self.sources, &e, pressed) else {
                    return Ok(None);
                };
                (e.sourceid, e.time, kind)
            }
            Event::XinputRawMotion(e) => {
                let (dx, dy) =
                    displacement(e.valuator_mask.first().copied().unwrap_or(0), &e.axisvalues);
                if dx == 0.0 && dy == 0.0 {
                    return Ok(None);
                }
                (e.sourceid, e.time, InputKind::Motion { dx, dy })
            }
            Event::XinputRawButtonPress(e) | Event::XinputRawButtonRelease(e) => {
                let kind = match e.detail {
                    4 | 5 if pressed => InputKind::Scroll {
                        delta: if e.detail == 4 { 1 } else { -1 },
                    },
                    1..=3 => InputKind::Button {
                        button: match e.detail {
                            1 => MouseButton::Left,
                            2 => MouseButton::Middle,
                            _ => MouseButton::Right,
                        },
                        pressed,
                        on_overlay: self.on_overlay().unwrap_or(false),
                    },
                    _ => return Ok(None),
                };
                (e.sourceid, e.time, kind)
            }
            _ => return Ok(None),
        };
        Ok(Some(InputEvent {
            source: self.sources.classify(sourceid),
            at: Instant::now(),
            server_time_ms: Some(server_ms),
            kind,
        }))
    }

    async fn next(&mut self, fd: &AsyncFd<OwnedFd>, desktop: &X11Desktop) -> XResult<InputEvent> {
        loop {
            while let Some(e) = self.conn.poll_for_event()? {
                // SendEvent has no device provenance. Server-generated
                // XTEST events carry their own slave ID.
                if e.sent_event() {
                    continue;
                }
                if matches!(
                    &e,
                    Event::XkbNewKeyboardNotify(_)
                        | Event::XkbMapNotify(_)
                        | Event::XkbStateNotify(_)
                ) || matches!(&e, Event::MappingNotify(m) if m.request == xproto::Mapping::KEYBOARD)
                {
                    let next = keyboard::LayoutState::read(&self.conn, self.xkb)?;
                    if self.layout.changed(&next) {
                        if !desktop.core.held().is_empty() {
                            desktop.release_all_inputs().await?;
                        }
                        self.keys.escape = next.escape;
                        self.keys.f8 = next.f8;
                        self.layout = next;
                    }
                    continue;
                }
                if let Some(event) = self.convert(e)? {
                    return Ok(event);
                }
            }
            fd.readable().await?.clear_ready();
        }
    }
}

// XI valuators are sparse. On a Y-only update axisvalues[0] is Y.
fn displacement(mask: u32, values: &[xinput::Fp3232]) -> (f64, f64) {
    let mut values = values
        .iter()
        .map(|v| f64::from(v.integral) + f64::from(v.frac) / 4294967296.0);
    let mut axis = |bit: u32| {
        if mask & bit != 0 {
            values.next().unwrap_or(0.0)
        } else {
            0.0
        }
    };
    (axis(1), axis(2))
}

pub(super) fn subscribe(
    desktop: X11Desktop,
) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
    // Install the XI selection before returning, even if the caller applies an
    // action before its first poll. Dropping the stream closes the connection.
    let sub = match Subscription::open() {
        Ok(sub) => sub,
        Err(error) => {
            return Box::pin(stream::once(async move {
                Err(DesktopError::Unavailable(error.to_string()))
            }));
        }
    };
    Box::pin(stream::try_unfold(
        (sub, None, desktop),
        |(mut sub, fd, desktop)| async move {
            let fd = match fd {
                Some(fd) => fd,
                None => {
                    let fd = sub
                        .conn
                        .stream()
                        .as_fd()
                        .try_clone_to_owned()
                        .map_err(backend)?;
                    // SAFETY: AsyncFd owns this dedicated duplicate for its entire lifetime.
                    unsafe { AsyncFd::register(fd) }.map_err(backend)?
                }
            };
            let event = sub.next(&fd, &desktop).await.map_err(backend)?;
            Ok(Some((event, (sub, Some(fd), desktop))))
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_f8_tracks_the_original_slave_and_code_across_map_changes() {
        let keyboard = |deviceid, name: &[u8]| xinput::XIDeviceInfo {
            deviceid,
            type_: DeviceType::SLAVE_KEYBOARD,
            attachment: 3,
            enabled: true,
            name: name.to_vec(),
            classes: vec![],
        };
        let sources = XInputSources::from_devices(&[
            keyboard(5, b"Virtual core XTEST keyboard"),
            keyboard(8, b"USB keyboard"),
            keyboard(9, b"Second keyboard"),
        ]);
        let mut keys = Hotkeys {
            f8: Some(74),
            ..Default::default()
        };
        let raw = |sourceid, detail, repeat| xinput::RawKeyPressEvent {
            sourceid,
            detail,
            flags: if repeat {
                xinput::KeyEventFlags::KEY_REPEAT
            } else {
                Default::default()
            },
            ..Default::default()
        };
        let f8 = |pressed| {
            Some(InputKind::Key {
                key: "F8".into(),
                pressed,
            })
        };
        assert_eq!(sources.classify(5), InputSource::Synthetic);
        for source in [5, 99] {
            assert_ne!(keys.key(&sources, &raw(source, 74, false), true), f8(true));
        }
        assert_eq!(keys.key(&sources, &raw(8, 74, true), true), None);
        assert_eq!(keys.key(&sources, &raw(8, 74, false), true), f8(true));
        assert_eq!(keys.key(&sources, &raw(8, 74, false), true), None);
        assert_eq!(keys.key(&sources, &raw(8, 74, true), false), None);
        for source in [5, 9] {
            assert_ne!(
                keys.key(&sources, &raw(source, 74, false), false),
                f8(false)
            );
        }
        keys.f8 = Some(75);
        assert_eq!(keys.key(&sources, &raw(8, 75, false), false), None);
        assert_eq!(keys.key(&sources, &raw(8, 74, false), false), f8(false));
        assert_ne!(keys.key(&sources, &raw(8, 74, false), true), f8(true));
        assert_eq!(keys.key(&sources, &raw(8, 75, false), true), f8(true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_drifting_server_never_moves_takeover_into_the_future() {
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let mut subscription = Subscription::open().unwrap();
        for time in [42, 90_042, 90_392, u32::MAX - 100, 249] {
            let press = xinput::RawKeyPressEvent {
                time,
                detail: u32::from(subscription.keys.escape),
                ..Default::default()
            };
            let event = subscription
                .convert(Event::XinputRawKeyPress(press))
                .unwrap()
                .unwrap();
            assert_eq!(event.at, Instant::now());
            assert_eq!(event.server_time_ms, Some(time));
        }
    }

    #[test]
    fn raw_axes_follow_mask_and_signed_fixed_point() {
        let raw = [xinput::Fp3232 {
            integral: -2,
            frac: 1 << 31,
        }];
        assert_eq!(displacement(2, &raw), (0.0, -1.5));
        assert_eq!(displacement(1, &raw), (-1.5, 0.0));
        assert_eq!(displacement(4, &raw), (0.0, 0.0));
    }
}
