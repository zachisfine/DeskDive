use super::*;
use core_graphics::event::{CGEventTap, CGEventTapOptions, CGEventTapPlacement, CallbackResult};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
};

unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
}

fn button_on_overlay(
    state: &HudState,
    source: InputSource,
    target: i64,
    recipient: i64,
    point: CGPoint,
) -> bool {
    use filter::Hit;
    let Some(hud) = state.visible else {
        return false;
    };
    if state.show_pending || !hud.ids_complete {
        return false;
    }
    let hit = if hud.panel.is_some_and(|rect| rect.contains(&point)) {
        Hit::Panel
    } else if hud.pill.is_some_and(|rect| rect.contains(&point)) {
        if hud.trusted_pill {
            Hit::TrustedPill
        } else {
            Hit::Pill
        }
    } else {
        Hit::Outside
    };
    filter::button_on_overlay(source, hud.ids, target, recipient, hit)
}

fn classify(
    event: &CGEvent,
    kind: Event,
    screens: &[Screen],
    f8: &mut PhysicalF8,
) -> Option<InputEvent> {
    use Event::*;
    let source = filter::event_source(
        event.get_integer_value_field(Field::EVENT_SOURCE_UNIX_PROCESS_ID),
        event.get_integer_value_field(Field::EVENT_SOURCE_USER_DATA),
        marker(),
    );
    let kind = match kind {
        MouseMoved | LeftMouseDragged | RightMouseDragged | OtherMouseDragged => {
            let loc = event.location();
            let wake_hover = HUD.lock().unwrap().visible.is_some_and(|h| {
                h.pill_surface.is_some_and(|s| s.contains(&loc))
                    && h.pill_ignoring == h.pill.is_some_and(|p| p.contains(&loc))
            });
            if wake_hover {
                crate::overlay::NativeOverlay::wake_hover();
            }
            let scale = screens
                .iter()
                .find(|s| s.points.contains(&loc))
                .map_or(1., |s| s.scale);
            InputKind::Motion {
                dx: event.get_integer_value_field(Field::MOUSE_EVENT_DELTA_X) as f64 * scale,
                dy: event.get_integer_value_field(Field::MOUSE_EVENT_DELTA_Y) as f64 * scale,
            }
        }
        LeftMouseDown | LeftMouseUp | RightMouseDown | RightMouseUp | OtherMouseDown
        | OtherMouseUp => {
            let button = match kind {
                LeftMouseDown | LeftMouseUp => MouseButton::Left,
                RightMouseDown | RightMouseUp => MouseButton::Right,
                _ => MouseButton::Middle,
            };
            let target = event.get_integer_value_field(
                Field::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
            );
            let recipient = event.get_integer_value_field(Field::EVENT_TARGET_UNIX_PROCESS_ID);
            let on_overlay = button_on_overlay(
                &HUD.lock().unwrap(),
                source,
                target,
                recipient,
                event.location(),
            );
            InputKind::Button {
                button,
                pressed: matches!(kind, LeftMouseDown | RightMouseDown | OtherMouseDown),
                on_overlay,
            }
        }
        ScrollWheel => InputKind::Scroll {
            delta: event.get_integer_value_field(Field::SCROLL_WHEEL_EVENT_DELTA_AXIS_1) as i32,
        },
        KeyDown | KeyUp | FlagsChanged => {
            let code = event.get_integer_value_field(Field::KEYBOARD_EVENT_KEYCODE) as u16;
            let repeat = event.get_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT) != 0;
            if code == KeyCode::ESCAPE && matches!(kind, KeyDown) && repeat {
                return None;
            }
            if code == KeyCode::F8 && matches!(kind, KeyDown | KeyUp) {
                f8.edge(source, matches!(kind, KeyDown), repeat)?
            } else {
                // Never expose ordinary key identities to the event stream.
                let key = if code == KeyCode::ESCAPE {
                    "Escape"
                } else {
                    "Key"
                }
                .into();
                let pressed = matches!(kind, KeyDown)
                    || (matches!(kind, FlagsChanged)
                        && event.get_flags().intersects(modifier(code)));
                InputKind::Key { key, pressed }
            }
        }
        _ => return None,
    };
    Some(InputEvent {
        server_time_ms: None,
        at: Instant::now(),
        kind,
        source,
    })
}

pub(super) fn events(
    screens: Arc<RwLock<Vec<Screen>>>,
) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
    use Event::*;
    if let Err(error) = require_permission(
        unsafe { CGPreflightListenEventAccess() },
        "Input Monitoring",
    ) {
        return Box::pin(futures::stream::once(async move { Err(error) }));
    }
    let (tx, rx) = tokio::sync::mpsc::channel(512);
    let (ready, installed) = std::sync::mpsc::channel();
    let result = std::thread::Builder::new()
        .name("Quartz input".into())
        .spawn(move || {
            let stopped = Cell::new(None);
            let f8 = RefCell::new(PhysicalF8::default());
            let result = CGEventTap::with_enabled(
                Tap::AnnotatedSession,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::ListenOnly,
                vec![
                    MouseMoved,
                    LeftMouseDragged,
                    RightMouseDragged,
                    OtherMouseDragged,
                    LeftMouseDown,
                    LeftMouseUp,
                    RightMouseDown,
                    RightMouseUp,
                    OtherMouseDown,
                    OtherMouseUp,
                    ScrollWheel,
                    KeyDown,
                    KeyUp,
                    FlagsChanged,
                ],
                |_, kind, event| {
                    if matches!(kind, TapDisabledByTimeout | TapDisabledByUserInput) {
                        stopped.set(Some("CGEventTap disabled"));
                    } else if let Some(event) =
                        classify(event, kind, &screens.read().unwrap(), &mut f8.borrow_mut())
                        && tx.try_send(Ok(event)).is_err()
                    {
                        stopped.set(Some("CGEventTap queue overflow"));
                    }
                    CallbackResult::Keep
                },
                || {
                    let _ = ready.send(());
                    // Deliver each event immediately, bounding shutdown time when idle.
                    while !tx.is_closed() && stopped.get().is_none() {
                        unsafe {
                            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, 1);
                        }
                    }
                },
            );
            if result.is_err() {
                let _ = tx.blocking_send(Err(DesktopError::Unavailable("CGEventTapCreate".into())));
            } else if let Some(error) = stopped.get() {
                let _ = tx.blocking_send(Err(DesktopError::Backend(error.into())));
            }
        });
    if let Err(error) = result {
        return Box::pin(futures::stream::once(async move {
            Err(DesktopError::Backend(error.to_string()))
        }));
    }
    // Install the tap before the first action can post an event.
    let _ = installed.recv();
    Box::pin(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_hit_tracks_quartz_points_and_hud_visibility() {
        use core_graphics::display::CGSize;
        let mut state = HudState::default();
        let area = CGRect::new(&CGPoint::new(-800., 60.), &CGSize::new(300., 100.));
        let hud = Hud {
            ids: [1, 2, 0],
            ids_complete: true,
            pill: Some(area),
            pill_surface: Some(area),
            pill_ignoring: false,
            trusted_pill: true,
            panel: None,
        };
        let hit = |state: &HudState, x| {
            button_on_overlay(
                state,
                InputSource::Physical,
                9,
                std::process::id().into(),
                CGPoint::new(x, 120.),
            )
        };
        state.publish(Some(hud));
        assert!(hit(&state, -580.));
        assert!(!hit(&state, -480.));
        state.begin_show();
        assert!(!hit(&state, -580.));
        state.publish(Some(Hud {
            ids_complete: false,
            ..hud
        }));
        assert!(!hit(&state, -580.));
        state.publish(None);
        assert!(!hit(&state, -580.));
    }

    #[test]
    fn control_return_is_only_a_takeover_key_even_without_our_marker() {
        assert!(!MacDesktop::initial_capabilities().keyboard_confirmation);
        for code in [KeyCode::RETURN, KeyCode::ANSI_KEYPAD_ENTER] {
            for (pid, tag, source) in [
                (0, 0, InputSource::Physical),
                (99, 0, InputSource::ExternalInjected),
                (99, marker(), InputSource::Synthetic),
            ] {
                // Quartz can retain the first user-data value on a reused event.
                let device = CGEventSource::new(Source::Private).unwrap();
                let event = CGEvent::new_keyboard_event(device, code, true).unwrap();
                event.set_flags(Flags::CGEventFlagControl);
                event.set_integer_value_field(Field::EVENT_SOURCE_UNIX_PROCESS_ID, pid);
                event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, tag);
                let press =
                    classify(&event, Event::KeyDown, &[], &mut PhysicalF8::default()).unwrap();
                assert_eq!(press.source, source);
                assert_eq!(
                    press.kind,
                    InputKind::Key {
                        key: "Key".into(),
                        pressed: true
                    }
                );
            }
        }
    }

    #[test]
    fn escape_repeat_and_own_marker_do_not_count_as_two_physical_presses() {
        // Construct in memory only. No tap installation or system event posting.
        let source = CGEventSource::new(Source::Private).unwrap();
        let event = CGEvent::new_keyboard_event(source, KeyCode::ESCAPE, true).unwrap();
        event.set_integer_value_field(Field::EVENT_SOURCE_UNIX_PROCESS_ID, 0);
        let mut f8 = PhysicalF8::default();
        let press = classify(&event, Event::KeyDown, &[], &mut f8).unwrap();
        assert_eq!(press.source, InputSource::Physical);
        assert_eq!(
            press.kind,
            InputKind::Key {
                key: "Escape".into(),
                pressed: true
            }
        );
        event.set_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT, 1);
        assert!(classify(&event, Event::KeyDown, &[], &mut f8).is_none());
        event.set_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT, 0);
        event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, marker());
        assert_eq!(
            classify(&event, Event::KeyDown, &[], &mut f8)
                .unwrap()
                .source,
            InputSource::Synthetic
        );
    }

    #[test]
    fn only_physical_f8_edges_change_the_latch() {
        let source = CGEventSource::new(Source::Private).unwrap();
        let event = CGEvent::new_keyboard_event(source, KeyCode::F8, true).unwrap();
        let mut f8 = PhysicalF8::default();
        let mut edge = |kind, pid, repeat| {
            event.set_integer_value_field(Field::EVENT_SOURCE_UNIX_PROCESS_ID, pid);
            event.set_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT, repeat);
            classify(&event, kind, &[], &mut f8).and_then(|event| event.f8_edge(true))
        };
        assert_eq!(edge(Event::KeyDown, 12, 0), None);
        assert_eq!(edge(Event::KeyDown, 0, 1), None);
        assert_eq!(edge(Event::KeyDown, 0, 0), Some(F8Edge::Down));
        assert_eq!(edge(Event::KeyDown, 0, 0), None);
        assert_eq!(edge(Event::KeyUp, 12, 0), None);
        assert_eq!(edge(Event::KeyUp, 0, 0), Some(F8Edge::Up));
        assert_eq!(edge(Event::KeyUp, 0, 0), None);
    }
}
