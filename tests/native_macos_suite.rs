use deskdive::desktop::{DesktopError, InputSource, Rect, TextEntryEvidence};
#[path = "control_support.rs"]
pub mod support;
#[path = "../src/overlay/macos/viewport.rs"]
mod viewport;
use viewport::clamp_viewport;
fn r(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}
#[test]
fn clipped_bitmap_preserves_source_coordinates() {
    let visible = r(-100, 10, 100, 80);
    assert_eq!(
        clamp_viewport(r(-120, 5, 40, 20), visible),
        Some((r(-100, 10, 20, 15), r(20, 5, 20, 15)))
    );
}
#[test]
fn viewport_edges_are_half_open() {
    let v = r(-100, 10, 100, 80);
    for b in [
        r(0, 10, 1, 1),
        r(-101, 9, 1, 1),
        r(-1, 90, 2, 1),
        r(-50, 20, 0, 5),
        r(-50, 20, 1, 0),
    ] {
        assert_eq!(clamp_viewport(b, v), None);
    }
    assert_eq!(
        clamp_viewport(r(-1, 89, 20, 20), v),
        Some((r(-1, 89, 1, 1), r(0, 0, 1, 1)))
    );
    assert_eq!(
        clamp_viewport(r(-101, 0, 200, 200), v),
        Some((v, r(1, 10, 100, 80)))
    );
    assert_eq!(clamp_viewport(v, v), Some((v, r(0, 0, 100, 80))));
    let edge = r(i32::MAX, 0, 1, 1);
    assert_eq!(clamp_viewport(edge, edge), Some((edge, r(0, 0, 1, 1))));
}

#[path = "../src/desktop/macos/protected.rs"]
mod protected;

#[test]
fn only_a_genuine_ax_no_value_is_an_absent_element() {
    use protected::ax_attribute;
    assert_eq!(ax_attribute(0, Some(7)), Ok(Some(7)));
    assert_eq!(ax_attribute::<i32>(-25212, None), Ok(None));
    for status in [-25205, -25204, -25202, 0] {
        assert!(ax_attribute::<i32>(status, None).is_err(), "{status}");
    }
    for status in [-25212, -25205, -25204] {
        assert!(ax_attribute(status, Some(7)).is_err(), "{status}");
    }
}

#[test]
fn missing_focus_needs_two_no_values_and_one_stable_named_window() {
    use protected::{Foreground, ax_attribute, merge_focus};
    let target = |pid, name: &str, window_id, window| Foreground {
        pid,
        application: name.into(),
        window_id,
        window,
    };
    let edit = || target(12, "TextEdit", 42, 1);
    let absent = || ax_attribute::<i32>(-25212, None);
    assert_eq!(
        merge_focus(edit(), absent(), absent(), edit()),
        TextEntryEvidence::UnknownFocus {
            application: "TextEdit".into(),
            window_id: "42".into(),
        }
    );
    for other in [
        target(13, "TextEdit", 42, 1),
        target(12, "Finder", 42, 1),
        target(12, "TextEdit", 43, 1),
        target(12, "TextEdit", 42, 2),
    ] {
        assert_eq!(
            merge_focus(edit(), absent(), absent(), other),
            TextEntryEvidence::Unavailable
        );
    }
    for (pid, name, id) in [(0, "TextEdit", 42), (12, "  ", 42), (12, "TextEdit", 0)] {
        let invalid = || target(pid, name, id, 1);
        assert_eq!(
            merge_focus(invalid(), absent(), absent(), invalid()),
            TextEntryEvidence::Unavailable
        );
    }
}

#[test]
fn conflicting_protected_or_failed_focus_cannot_clear_entry_or_offer_recovery() {
    use TextEntryEvidence::*;
    use protected::{Foreground, ProtectedEntryReason::*, ax_attribute, merge_focus};
    let target = || Foreground {
        pid: 12,
        application: "TextEdit".into(),
        window_id: 42,
        window: 1,
    };
    let merge = |system, app| merge_focus(target(), system, app, target());
    let missing = ax_attribute(-25212, None);
    let field = ax_attribute(0, Some(7));
    assert_eq!(merge(field, field), Clear);
    assert_eq!(merge(field, Ok(Some(8))), Unavailable);
    for result in [field, missing] {
        for failure in [
            ax_attribute(-25205, None),
            ax_attribute(-25204, None),
            ax_attribute(0, None),
            Err(Untrusted),
        ] {
            assert_eq!(merge(failure, result), Unavailable);
            assert_eq!(merge(result, failure), Unavailable);
        }
        for protected in [Err(SecureField), Err(SecureInput)] {
            assert_eq!(merge(result, protected), Protected);
            assert_eq!(merge(protected, result), Protected);
        }
    }
    assert_eq!(merge(missing, field), Unavailable);
    assert_eq!(merge(field, missing), Unavailable);
}

#[test]
fn unknown_focus_is_evidence_only_and_never_discloses_the_target_on_rejection() {
    use TextEntryEvidence::*;
    protected::require_clear(Clear).unwrap();
    for evidence in [
        UnknownFocus {
            application: "TextEdit".into(),
            window_id: "1432".into(),
        },
        Protected,
        Unavailable,
    ] {
        let error = protected::require_clear(evidence).unwrap_err().to_string();
        assert!(!error.contains("TextEdit") && !error.contains("1432"));
    }
}

#[test]
fn protected_input_requires_positive_focus_evidence() {
    use protected::{ProtectedEntryReason::*, ax_attribute, check_roles as check, check_trust};
    let role = Some("AXTextField");
    let sub = ax_attribute(0, Some("AXSearchField"));
    let secure = Some("AXSecureTextField");
    assert_eq!(check_trust(false, true), Ok(()));
    assert_eq!(check_trust(true, false), Err(SecureInput));
    assert_eq!(check_trust(true, true), Err(SecureInput));
    assert_eq!(check_trust(false, false), Err(Untrusted));
    assert_eq!(check(role, sub), Ok(()));
    assert_eq!(check(secure, Ok(None)), Err(SecureField));
    assert_eq!(check(role, Ok(secure)), Err(SecureField));
    assert_eq!(check(None, Ok(secure)), Err(SecureField));
    assert_eq!(check(secure, Err(QueryFailed)), Err(SecureField));
    for status in [-25212, -25205] {
        for control in ["AXTextField", "AXTextArea"] {
            assert_eq!(check(Some(control), ax_attribute(status, None)), Ok(()));
        }
    }
    for missing in [None, Some("")] {
        assert_eq!(check(missing, Ok(None)), Err(QueryFailed));
        assert_eq!(check(missing, Ok(Some("AXSearchField"))), Err(QueryFailed));
    }
    for invalid in [
        ax_attribute(-25204, None),
        ax_attribute(0, None),
        Ok(Some("")),
    ] {
        assert_eq!(check(role, invalid), Err(QueryFailed));
    }
}
#[path = "../src/desktop/macos/filter.rs"]
mod filter;
#[test]
fn filters_survive_only_unchanged_or_shrinking_visibility() {
    use filter::FilterCacheState;
    let key = |display, generation, ids| FilterCacheState {
        display,
        generation,
        ids,
    };
    let all = key(1, 1, [9, 2, 4]);
    let pair = key(1, 1, [2, 9, 0]);
    let hidden = key(1, 1, [0; 3]);
    assert!(all.covers(key(1, 1, [4, 9, 2])));
    assert!(all.covers(pair));
    assert!(pair.covers(hidden));
    assert!(!hidden.covers(pair));
    assert!(!pair.covers(all));
    assert!(!pair.covers(key(1, 1, [9, 7, 0])));
    assert!(!pair.covers(key(2, 1, [9, 0, 0])));
    assert!(!pair.covers(key(1, 2, [9, 2, 0])));
    assert!(!pair.covers(key(1, 2, [9, 0, 0])));
    assert!(!pair.covers(key(1, 0, [9, 0, 0])));
}
#[path = "../src/overlay/macos/wake.rs"]
mod wake;
#[test]
fn wake_before_wait_is_not_lost() {
    use std::{sync::Arc, time::Duration};
    let signal = Arc::new(wake::Signal::default());
    signal.notify();
    assert!(signal.wait(Some(Duration::ZERO)));
    assert!(!signal.wait(Some(Duration::ZERO)));
    let other = signal.clone();
    let t = std::thread::spawn(move || other.notify());
    assert!(signal.wait(None));
    t.join().unwrap();
}
#[test]
fn retina_visible_frame_rounds_inward_on_negative_display() {
    let screen = r(-2000, -200, 2000, 1600);
    assert_eq!(
        viewport::visible_pixels(
            screen,
            (-1000., 100., 800.),
            (-980.25, 110., 980.25, 765.75),
            2.
        ),
        r(-1960, -151, 1960, 1531)
    );
}
#[test]
fn clipped_pointer_uses_full_bitmap_for_hit_testing() {
    let v = viewport::Viewport {
        screen: r(100, 20, 20, 50),
        crop_offset: (10, 5),
    };
    assert_eq!(v.coordinates((2, 3)), ((102, 23), (12, 8)));
    assert_eq!(v.coordinates((-5, 60)), ((95, 80), (5, 65)));
}
#[test]
fn pointer_rejects_unproven_clicks_and_keeps_drag_outside_region() {
    use viewport::Pointer;
    let mut p = Pointer::default();
    assert!(!p.accepts(1, (2, 2), true));
    p.region = Some(r(1, 1, 4, 4));
    assert!(!p.accepts(1, (2, 2), false));
    assert!(!p.accepts(1, (5, 2), true));
    assert!(!p.accepts(4, (2, 2), false));
    assert!(p.accepts(1, (2, 2), true));
    assert!(p.accepts(6, (10, 20), true));
    assert!(!p.accepts(2, (10, 20), false));
    assert!(p.accepts(2, (10, 20), true));
    assert!(!p.accepts(6, (10, 20), true));
    assert!(p.accepts(4, (2, 2), true));
    assert!(p.accepts(9, (10, 20), false));
}
#[test]
fn damage_across_displays_maps_both_source_and_destination() {
    let patch = r(90, 30, 25, 30);
    assert_eq!(
        viewport::damage_region(patch, r(100, 40, 80, 60)),
        Some((r(10, 10, 15, 20), r(0, 0, 15, 20)))
    );
    assert_eq!(
        viewport::damage_region(patch, r(0, 0, 100, 80)),
        Some((r(0, 0, 10, 30), r(90, 30, 10, 30)))
    );
    assert_eq!(viewport::damage_region(patch, r(115, 0, 100, 80)), None);
}
#[cfg(not(target_os = "macos"))]
#[path = "../src/tray/macos.rs"]
mod tray_macos;

#[cfg(not(target_os = "macos"))]
use deskdive::overlay;

#[cfg(not(target_os = "macos"))]
#[test]
fn status_item_keeps_distinct_recording_tags_when_the_menu_refreshes() {
    use deskdive::{
        i18n::{I18nCatalog, Locale, MsgKey},
        recording::RecordingState,
    };
    let mut panel = overlay::panel::QuickPanel::default();
    panel.settings.locale = Locale::Ru;
    let ru = I18nCatalog::new(Locale::Ru);
    let (start, label) = tray_macos::recording_entry(&panel).unwrap();
    assert_eq!(label, ru.text(MsgKey::RecStart));
    panel.recording.state = RecordingState::ProtectedPaused;
    let (stop, label) = tray_macos::recording_entry(&panel).unwrap();
    assert_eq!(label, ru.text(MsgKey::RecStop));
    assert_ne!(start, stop);
    assert!(panel.tray_tooltip().contains("REC 00:00"));
    panel.recording.state = RecordingState::Unavailable;
    assert!(tray_macos::recording_entry(&panel).is_none());
}

#[test]
fn ordered_out_ids_are_omitted_but_missing_live_ids_fail_closed() {
    use filter::{active_ids, valid_hud};
    assert_eq!(active_ids([0; 3]), ([0; 3], 0));
    assert_eq!(active_ids([6, 0, 2]), ([2, 6, 0], 2));
    assert_eq!(active_ids([3, 9, 1]), ([1, 3, 9], 3));
    for (pill_surface, hit_region) in [(true, true), (false, false), (true, false)] {
        for panel in [false, true] {
            let ids = [
                3,
                if pill_surface { 9 } else { 0 },
                if panel { 1 } else { 0 },
            ];
            assert!(valid_hud(ids, pill_surface, panel));
            assert_eq!(
                active_ids(ids).1,
                1 + usize::from(pill_surface) + usize::from(panel)
            );
            assert_eq!(filter::on_overlay(ids, 0, hit_region), hit_region);
            for index in 0..3 {
                let mut invalid = ids;
                invalid[index] = if ids[index] == 0 { 7 } else { 0 };
                assert!(!valid_hud(invalid, pill_surface, panel));
            }
        }
    }
}

#[test]
fn quartz_distinguishes_hardware_our_marker_and_other_event_generators() {
    use InputSource::*;
    let origin = |pid, data| filter::event_source(pid, data, 123);
    assert_eq!(origin(0, 0), Physical);
    assert_eq!(origin(0, 123), Synthetic);
    assert_eq!(origin(99, 123), Synthetic);
    assert_eq!(origin(99, 0), ExternalInjected);
    assert_eq!(origin(-1, 0), ExternalInjected);
}

#[test]
fn monitor_falls_back_to_geometry_only_for_unknown_targets() {
    use filter::on_overlay;
    let shown = [1, 2, 3];
    assert!(on_overlay(shown, 2, false));
    assert!(on_overlay(shown, 3, false));
    assert!(!on_overlay([1, 2, 0], 3, true));
    assert!(!on_overlay(shown, 1, true));
    assert!(on_overlay(shown, 0, true));
    assert!(!on_overlay(shown, 0, false));
}

#[test]
fn mismatched_quartz_window_needs_a_physical_hit_on_our_live_trusted_pill() {
    use InputSource::*;
    use filter::Hit::*;
    let own = i64::from(std::process::id());
    let hit = |source, target, recipient, region| {
        filter::button_on_overlay(source, [1, 2, 3], target, recipient, region)
    };
    assert!(hit(Physical, 9, own, TrustedPill));
    assert!(hit(Physical, 2, 0, TrustedPill));
    assert!(hit(Physical, 0, 0, Panel));
    assert!(!hit(Physical, 9, 0, TrustedPill));
    for region in [Pill, Panel, Outside] {
        assert!(!hit(Physical, 9, own, region));
    }
    for target in [0, 2, 9] {
        assert!(!hit(Physical, target, own + 1, TrustedPill));
        assert!(!hit(ExternalInjected, target, own, TrustedPill));
        assert!(!hit(Synthetic, target, own, TrustedPill));
    }
    assert!(!filter::button_on_overlay(
        Physical,
        [1, 0, 3],
        9,
        own,
        TrustedPill
    ));
}

#[test]
fn panel_only_accepts_physical_down_within_visible_crop() {
    let v = viewport::Viewport {
        screen: r(200, -100, 12, 6),
        crop_offset: (4, 10),
    };
    assert!(v.panel_click(1, true, (201, -99)));
    assert!(!v.panel_click(1, false, (201, -99)));
    assert!(!v.panel_click(2, true, (201, -99)));
    assert!(!v.panel_click(1, true, (212, -99)));
}

#[test]
fn protected_key_down_guards_text_and_cmd_v_without_blocking_releases_or_controls() {
    assert!(protected::is_protected_key_down("a", false));
    assert!(protected::is_protected_key_down(" ", false));
    assert!(protected::is_protected_key_down("space", false));
    assert!(protected::is_protected_key_down("v", true));
    assert!(protected::is_protected_key_down("V", true));
    assert!(!protected::is_protected_key_down("a", true));
    assert!(!protected::is_protected_key_down("Escape", false));
    assert!(!protected::is_protected_key_down("Return", false));
    assert!(!protected::is_protected_key_down("Backspace", false));
    assert!(!protected::is_protected_key_down("Shift", false));
    assert!(!protected::is_protected_key_down("Left", false));
}

#[tokio::test]
async fn tab_then_paste_and_successive_printable_keys_probe_the_current_focus() {
    use deskdive::desktop::{DesktopBackend, FakeDesktop, Primitive};

    for sequence in [["Tab", "Meta", "v"], ["a", "Tab", "b"]] {
        let desktop = FakeDesktop::new();
        let obs = desktop.observe(Default::default()).await.unwrap();
        let chord: Vec<String> = sequence.into_iter().map(String::from).collect();
        let mut keys = desktop.apply(
            obs.observation_id,
            Primitive::Key {
                chord: chord.clone(),
            },
            Default::default(),
        );
        // The fake driver yields after each down. Hold the prefix exactly as
        // it would be when the next key asks AX about the focused field.
        for index in 0..chord.len() {
            let focus = desktop.clone();
            let result = protected::before_key_down(
                &chord[index],
                &chord[..index],
                &Default::default(),
                &Default::default(),
                move || match focus.held_keys().as_slice() {
                    [] => TextEntryEvidence::Clear,
                    [_] => panic!("Modifiers and Tab must not probe"),
                    _ => TextEntryEvidence::Protected,
                },
            )
            .await;
            if index + 1 == chord.len() {
                assert!(result.unwrap_err().to_string().contains("Protected"));
                assert_eq!(desktop.held_keys(), chord[..index]);
            } else {
                result.unwrap();
                assert!(futures::poll!(&mut keys).is_pending());
            }
        }
        drop(keys);
        assert!(desktop.held_keys().is_empty());
    }
}

#[tokio::test]
async fn interrupting_a_blocked_paste_probe_releases_on_the_same_loop_before_100_ms() {
    use deskdive::desktop::{DesktopBackend, FakeDesktop, MouseButton, Primitive};
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;

    for cancel_action in [true, false] {
        let desktop = FakeDesktop::new();
        let obs = desktop.observe(Default::default()).await.unwrap();
        desktop
            .apply(
                obs.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                Default::default(),
            )
            .await
            .unwrap();
        let token = CancellationToken::new();
        let interrupted = CancellationToken::new();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (resume, blocked) = mpsc::channel();
        let chord = vec!["Meta".into(), "v".into()];
        let mut keys = desktop.apply(
            obs.observation_id,
            Primitive::Key {
                chord: chord.clone(),
            },
            token.clone(),
        );
        assert!(futures::poll!(&mut keys).is_pending());
        let paste = async {
            let result =
                protected::before_key_down("v", &chord[..1], &token, &interrupted, move || {
                    started.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(2)).unwrap();
                    TextEntryEvidence::Clear
                })
                .await;
            assert!(matches!(result, Err(DesktopError::Cancelled)));
            drop(keys);
            Instant::now()
        };
        let interrupt = async {
            waiting.await.unwrap();
            assert_eq!(desktop.held_keys(), ["Meta"]);
            assert_eq!(desktop.held_buttons(), [MouseButton::Left]);
            let start = Instant::now();
            if cancel_action {
                token.cancel();
            } else {
                interrupted.cancel();
            }
            start
        };
        // The AX worker stays blocked until cancellation and release both finish.
        let (released, start) = tokio::join!(paste, interrupt);
        resume.send(()).unwrap();
        assert!(released.duration_since(start) < Duration::from_millis(100));
        assert!(desktop.held_buttons().is_empty() && desktop.held_keys().is_empty());
    }
}

#[tokio::test]
async fn paste_preflight_checks_command_aliases_and_skips_control_chords() {
    for key in ["Meta", "Cmd", "Command", "Super", "Win"] {
        assert!(
            protected::before_key_down(
                "V",
                &[key.into()],
                &Default::default(),
                &Default::default(),
                || { TextEntryEvidence::Protected }
            )
            .await
            .is_err()
        );
    }
    protected::before_key_down(
        "a",
        &["Cmd".into()],
        &Default::default(),
        &Default::default(),
        || panic!("control chord must not probe"),
    )
    .await
    .unwrap();
}

#[test]
fn companion_pass_through_ignores_painted_halo_margin_and_maps_interactive_points() {
    let region = Some(r(20, 20, 56, 56));
    let mut pointer = viewport::Pointer::default();
    pointer.region = region;
    assert!(viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(pointer.accepts(1, (40, 40), true));
    assert!(!viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(pointer.accepts(2, (13, 48), true));
    assert!(viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(!viewport::should_ignore_mouse(
        region,
        Some((40, 40)),
        false
    ));
    assert!(viewport::should_ignore_mouse(None, Some((40, 40)), false));
    let vp = viewport::Viewport {
        screen: r(0, 0, 76, 96),
        crop_offset: (20, 0),
    };
    assert_eq!(
        viewport::hit_rect_in_points(Some(r(20, 20, 56, 56)), vp, (100., 50.), 2.0),
        Some((100., 60., 28., 28.))
    );
    assert_eq!(
        viewport::hit_rect_in_points(Some(r(0, 20, 18, 56)), vp, (100., 50.), 2.0),
        None
    );
}

// Supply only the private HUD event sink when compiling the actual AppKit
// editor on hosts without AppKit. No input behavior is implemented here.
#[cfg(not(target_os = "macos"))]
mod native {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ImeEdit {
        pub text: String,
        pub selected: Option<std::ops::Range<usize>>,
        pub replacement: Option<std::ops::Range<usize>>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum UiInput {
        Text(String),
        Preedit(ImeEdit),
        CommitText(ImeEdit),
        CancelComposition,
        Backspace,
        Enter,
        Escape,
    }
}

#[cfg(not(target_os = "macos"))]
#[rustfmt::skip] // Also formatted via overlay/mod.rs with its normal module search path.
#[path = "../src/overlay/macos.rs"]
mod macos;

#[cfg(not(target_os = "macos"))]
mod ime {
    use super::macos::*;
    use super::native::{ImeEdit, UiInput::*};

    const NONE: TextRange = TextRange::NONE;
    fn r(location: usize, length: usize) -> TextRange {
        TextRange { location, length }
    }

    #[test]
    fn pinyin_replaces_once_and_waits_for_another_return() {
        let mut e = Editor::default();
        e.focus("a😀b".into(), None);
        e.input(MARK, "ni", r(2, 0), r(1, 2));
        e.input(MARK, "ni hao", r(3, 3), NONE);
        assert_eq!(e.document(), ("ani haob".into(), r(1, 6), r(4, 3)));
        assert_eq!(
            e.events.last(),
            Some(&Preedit(ImeEdit {
                text: "ni hao".into(),
                selected: Some(3..6),
                replacement: Some(1..5),
            }))
        );
        e.events.clear();
        e.input(INSERT, "你好", NONE, NONE);
        e.input(UNMARK, "", NONE, NONE);
        assert_eq!(
            e.events,
            [CommitText(ImeEdit {
                text: "你好".into(),
                selected: None,
                replacement: Some(1..5),
            })]
        );
        assert_eq!(e.document(), ("a你好b".into(), NONE, r(3, 0)));
        e.input(ENTER, "", NONE, NONE);
        assert!(matches!(
            take_inputs(&mut e.events).as_slice(),
            [CommitText(_)]
        ));
        assert_eq!(take_inputs(&mut e.events), [Enter]);
    }

    #[test]
    fn explicit_commit_can_cover_the_mark_and_adjacent_draft_text() {
        let mut e = Editor::default();
        e.focus("A😀BC".into(), None);
        e.input(MARK, "にほん", r(3, 0), r(1, 2));
        e.input(INSERT, "日本", NONE, r(1, 4));
        assert_eq!(e.document(), ("A日本C".into(), NONE, r(3, 0)));
        assert!(matches!(e.events.last(), Some(CommitText(edit))
            if edit.replacement == Some(1..6) && edit.text == "日本"));
        e.input(INSERT, "語", NONE, NONE);
        assert_eq!(e.document(), ("A日本語C".into(), NONE, r(4, 0)));
        e.input(DELETE, "", NONE, NONE);
        assert_eq!(e.document(), ("A日本C".into(), NONE, r(3, 0)));
    }

    #[test]
    fn japanese_partial_mark_and_document_replacement_use_distinct_origins() {
        let mut e = Editor::default();
        e.focus("😀".into(), None);
        e.input(MARK, "にほんご", r(0, 3), NONE);
        e.input(MARK, "日本", r(0, 2), r(0, 3));
        assert_eq!(e.document(), ("😀日本ご".into(), r(2, 3), r(2, 2)));
        e.input(ENTER, "", NONE, NONE);
        assert!(matches!(e.events.last(), Some(Preedit(_))));
        e.input(INSERT, "語", NONE, r(4, 1));
        assert_eq!(e.document(), ("😀日本語".into(), NONE, r(5, 0)));
        assert!(matches!(e.events.last(), Some(CommitText(edit)) if edit.text == "日本語"));
        e.input(MARK, "かな", r(2, 0), NONE);
        e.events.clear();
        e.input(UNMARK, "", NONE, NONE);
        e.input(UNMARK, "", NONE, NONE);
        assert_eq!(e.events.len(), 1);
        assert!(matches!(&e.events[0], CommitText(edit) if edit.text == "かな"));
    }

    #[test]
    fn surrogate_boundaries_reject_invalid_edits_without_changing_the_mark() {
        let mut e = Editor::default();
        e.focus("😀旧".into(), None);
        for bad in [r(1, 0), r(0, 1), r(2, usize::MAX), r(4, 0)] {
            e.input(MARK, "x", NONE, bad);
            e.input(INSERT, "x", NONE, bad);
        }
        assert!(e.events.is_empty());
        e.input(MARK, "𠮷野", r(0, 2), r(2, 1));
        assert!(
            matches!(e.events.last(), Some(Preedit(edit)) if edit.selected == Some(0..4) && edit.replacement == Some(4..7))
        );
        e.input(MARK, "𠮷野", r(1, 1), NONE);
        e.input(INSERT, "x", NONE, r(3, 1));
        e.input(MARK, "x", NONE, r(0, 1));
        e.input(INSERT, "\r", NONE, NONE);
        assert_eq!(e.events.len(), 1);
        assert_eq!(e.document(), ("😀𠮷野".into(), r(2, 3), r(2, 2)));
    }

    #[test]
    fn escape_cancels_the_mark_before_the_editor_and_blank_input_does_not_submit() {
        let mut e = Editor::default();
        e.focus("".into(), None);
        e.input(ENTER, "", NONE, NONE);
        e.input(INSERT, " ", NONE, NONE);
        e.input(ENTER, "", NONE, NONE);
        e.input(DELETE, "", NONE, NONE);
        assert_eq!(e.events, [Text(" ".into()), Backspace]);
        e.input(INSERT, "😀", NONE, NONE);
        e.input(MARK, "pin", NONE, r(0, 2));
        e.events.clear();
        e.input(CANCEL, "", NONE, NONE);
        e.input(UNMARK, "", NONE, NONE);
        assert_eq!(e.events, [CancelComposition]);
        assert_eq!(e.document(), ("😀".into(), NONE, r(2, 0)));
        e.input(CANCEL, "", NONE, NONE);
        assert_eq!(e.events.last(), Some(&Escape));
    }

    #[test]
    fn capture_restores_only_the_current_edit_and_focus_loss_discards_it() {
        let mut e = Editor::default();
        e.focus("draft".into(), None);
        e.input(MARK, "かな", r(0, 2), r(1, 3));
        let Some(Preedit(edit)) = e.events.pop() else {
            panic!("expected marked text")
        };
        let before = e.document();
        e.blur(true);
        e.input(UNMARK, "", NONE, NONE);
        e.input(INSERT, "仮名", NONE, NONE);
        e.focus("draft".into(), Some(edit));
        assert_eq!(e.document(), before);
        assert!(e.events.is_empty());
        e.blur(true);
        e.focus("other".into(), None);
        assert_eq!(e.document(), ("other".into(), NONE, r(5, 0)));
        e.input(MARK, "ni", NONE, NONE);
        e.blur(false);
        e.input(UNMARK, "", NONE, NONE);
        assert!(e.events.is_empty());
        assert_eq!(e.document(), (String::new(), NONE, r(0, 0)));
    }

    #[test]
    fn paused_composition_commits_once_and_permanent_blur_drops_late_callbacks() {
        let mut e = Editor::default();
        e.focus("ab".into(), None);
        e.input(MARK, "ni", r(2, 0), r(1, 0));
        let Some(Preedit(mark)) = e.events.pop() else {
            panic!("missing preedit")
        };
        let marked = e.document();
        for _ in 0..32 {
            e.blur(true);
            e.input(INSERT, "stale", NONE, NONE);
            e.input(UNMARK, "", NONE, NONE);
            e.focus("ab".into(), Some(mark.clone()));
            assert_eq!(e.document(), marked);
            assert!(e.events.is_empty());
        }
        e.input(INSERT, "你", NONE, NONE);
        e.input(UNMARK, "", NONE, NONE);
        assert!(matches!(&e.events[..], [CommitText(edit)] if edit.text == "你"));
        assert_eq!(e.document(), ("a你b".into(), NONE, r(2, 0)));
        e.input(MARK, "かな", r(0, 2), r(1, 1));
        e.blur(false);
        e.input(INSERT, "仮名", NONE, NONE);
        e.input(CANCEL, "", NONE, NONE);
        e.focus("new".into(), None);
        e.input(UNMARK, "", NONE, NONE);
        assert!(e.events.is_empty());
        assert_eq!(e.document(), ("new".into(), NONE, r(3, 0)));
    }

    #[test]
    fn candidate_uses_cropped_bitmap_and_retina_window_points() {
        let pixels = (80, 20, 32, 36);
        assert_eq!(
            candidate_rect(pixels, (12, 4), 44., 2.),
            (34., 18., 16., 18.)
        );
        assert_eq!(
            candidate_rect((46, 10, 0, 18), (0, 0), 44., 1.),
            (46., 16., 0., 18.)
        );
    }
}

#[test]
fn input_view_and_fixture_use_the_correct_rect_dispatch_for_each_apple_abi() {
    let view = include_str!("../src/overlay/macos/input.m");
    let fixture = include_str!("fixtures/ime_input.m");
    for source in [view, fixture] {
        let (_, dispatch) = source.split_once("#if defined(__x86_64__)").unwrap();
        let (intel, other) = dispatch.split_once("#else").unwrap();
        let (arm, _) = other.split_once("#endif").unwrap();
        assert!(intel.contains("((void (*)(NSRect *, id, SEL,"));
        assert!(intel.contains("objc_msgSend_stret)"));
        assert!(arm.contains("((NSRect (*)(id, SEL,"));
        assert!(arm.contains("objc_msgSend)"));
        assert!(!arm.contains("objc_msgSend_stret"));
    }
    assert!(view.contains("NSView <NSTextInputClient>"));
    assert!(view.contains("interpretKeyEvents:"));
    assert!(view.contains("invalidateCharacterCoordinates"));
    assert!(fixture.contains("../../src/overlay/macos/input.m"));
    assert!(fixture.contains("((NSRange (*)(id, SEL))objc_msgSend)"));
}

// W3.8: exercise the shared contracts on every host. The Aqua tests below
// additionally use the actual MacDesktop, AX acquisition and Quartz event taps.
#[test]
fn quartz_ledger_retains_press_time_codes_and_failed_modifier_ups() {
    use deskdive::desktop::PressedKeys;

    // Include the native modifier mask in the saved stroke, just as Quartz does.
    let shift = (56_u16, 0x0002_0000_u64);
    let command = (55, 0x0010_0000);
    let old_key = (8, 0);
    let new_key = (9, 0);
    let mut ledger = PressedKeys::default();
    let mut sent = Vec::new();
    for (name, stroke) in [("shift", shift), ("cmd", command), ("layout-key", old_key)] {
        ledger
            .press(name, [stroke], |stroke, down| {
                sent.push((stroke, down));
                Ok::<_, ()>(())
            })
            .unwrap();
    }
    assert_eq!(sent, [(shift, true), (command, true), (old_key, true)]);

    // A release previews the retained stroke without acknowledging it. Even
    // if resolving this name now would yield another code, only the old up is owed.
    assert_eq!(ledger.release("layout-key", Err), Err(old_key));
    assert!(ledger.held("layout-key"));
    assert_eq!(ledger.release("cmd", Err), Err(command));
    assert_eq!(
        ledger.strokes().copied().collect::<Vec<_>>(),
        [shift, command, old_key]
    );
    let mut released = Vec::new();
    for name in ["layout-key", "cmd", "shift", "layout-key", "cmd"] {
        ledger
            .release(name, |stroke| {
                released.push(stroke);
                Ok::<_, ()>(())
            })
            .unwrap();
    }
    assert_eq!(released, [old_key, command, shift]);
    assert_eq!(ledger.strokes().count(), 0);
    ledger
        .press("layout-key", [new_key], |stroke, down| {
            assert_eq!((stroke, down), (new_key, true));
            Ok::<_, ()>(())
        })
        .unwrap();
    ledger
        .release("layout-key", |stroke| {
            assert_eq!(stroke, new_key);
            Ok::<_, ()>(())
        })
        .unwrap();
    assert!(ledger.press("shift", [shift], |_, _| Err(())).is_err());
    assert!(!ledger.held("shift"));
}

#[test]
fn quartz_physical_f8_latch_survives_injected_edges_and_autorepeat() {
    use deskdive::desktop::{F8Edge, InputEvent, InputKind, PhysicalF8};

    let mut latch = PhysicalF8::default();
    let mut edge = |pid, data, pressed, repeat| {
        let source = filter::event_source(pid, data, 123);
        latch.edge(source, pressed, repeat).map(|kind| {
            let event = InputEvent {
                source,
                kind,
                at: tokio::time::Instant::now(),
                server_time_ms: None,
            };
            assert_eq!(event.source, InputSource::Physical);
            assert_eq!(
                event.kind,
                InputKind::Key {
                    key: "F8".into(),
                    pressed,
                }
            );
            assert_eq!(event.f8_edge(false), None);
            event.f8_edge(true).unwrap()
        })
    };
    assert_eq!(edge(0, 0, false, false), None);
    assert_eq!(edge(0, 0, true, true), None);
    assert_eq!(edge(0, 123, true, false), None);
    assert_eq!(edge(321, 0, true, false), None);
    for _ in 0..2 {
        assert_eq!(edge(0, 0, true, false), Some(F8Edge::Down));
        for (pid, tag) in [(0, 123), (321, 123), (321, 0)] {
            assert_eq!(edge(pid, tag, true, false), None);
            assert_eq!(edge(pid, tag, false, false), None);
        }
        assert_eq!(edge(0, 0, true, true), None);
        assert_eq!(edge(0, 0, true, false), None);
        assert_eq!(edge(0, 0, false, true), None);
        assert_eq!(edge(0, 0, false, false), Some(F8Edge::Up));
        assert_eq!(edge(0, 0, false, false), None);
    }
}

#[tokio::test]
async fn reviewed_dual_no_value_is_scoped_to_the_exact_focus_and_action() {
    use TextEntryEvidence::*;
    use std::future::ready;

    let focus = |window_id| protected::Foreground {
        pid: 12,
        application: "Editor".into(),
        window_id,
        window: window_id,
    };
    let absent = protected::ax_attribute(-25212, None);
    let evidence = |id| protected::merge_focus(focus(id), absent, absent, focus(id));
    let reviewed = evidence(42);
    assert!(matches!(reviewed, UnknownFocus { .. }));
    for changed in [evidence(43), Clear, Protected, Unavailable] {
        let mut samples = [reviewed.clone(), changed, reviewed.clone()].into_iter();
        let mut posted = String::new();
        protected::with_reviewed_focus(reviewed.clone(), async {
            let result = protected::type_text(
                "你好x",
                || ready(Ok(samples.next().unwrap())),
                |ch| {
                    posted.push(ch);
                    Ok(())
                },
            )
            .await;
            assert!(result.is_err());
            assert_eq!(posted, "你");
            assert_eq!(samples.len(), 1);
            // Even a return to the originally reviewed window needs fresh assent.
            assert!(protected::require_clear(reviewed.clone()).is_err());
        })
        .await;
    }
    protected::with_reviewed_focus(reviewed.clone(), async {
        protected::guard_key_down(
            "v",
            &["Cmd".into()],
            &Default::default(),
            &Default::default(),
            ready(Ok(reviewed.clone())),
        )
        .await
        .unwrap();
    })
    .await;
    assert!(protected::require_clear(reviewed).is_err());
}

mod entry_policy {
    use super::{TextEntryEvidence, protected, support};
    use deskdive::{
        control::{
            Action, ControlConfig, ControlHandle, ResultMsg, SessionState, UnknownTextFocus,
            Update, start_control,
        },
        desktop::*,
        models::{ModelBundle, NoopDecider},
        overlay::{NoopOverlay, Overlay},
    };
    use futures::{future::BoxFuture, stream::BoxStream};
    use std::sync::{Arc, Mutex, atomic::Ordering};
    use tokio_util::sync::CancellationToken;

    struct Quartz {
        io: Arc<support::Harness>,
        entry: Mutex<TextEntryEvidence>,
    }

    // Only the native evidence and capability are injected. Owner admission,
    // policy, review construction and resolution all use the real runtime.
    impl DesktopBackend for Quartz {
        fn capabilities(&self) -> Capabilities {
            let mut caps = self.io.capabilities();
            caps.intervention.as_mut().unwrap().source = InterventionSource::QuartzEventTap;
            caps
        }

        fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
            Box::pin(std::future::ready(Ok(self.entry.lock().unwrap().clone())))
        }

        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.io.observe(request)
        }

        fn preflight<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
            self.io.preflight(target)
        }

        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            self.io.apply(id, primitive, token)
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            DesktopBackend::events(self.io.as_ref())
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.io.release_all_inputs()
        }
    }

    async fn start(
        entry: TextEntryEvidence,
        config: ControlConfig,
        trusted_review: bool,
    ) -> (Arc<Quartz>, ControlHandle) {
        let io = Arc::new(support::Harness::default());
        io.window.store(42, Ordering::Relaxed);
        let desktop = Arc::new(Quartz {
            io: io.clone(),
            entry: Mutex::new(entry),
        });
        let overlay: Arc<dyn Overlay> = if trusted_review {
            io.clone()
        } else {
            Arc::new(NoopOverlay::default())
        };
        let control = start_control(
            config,
            desktop.clone(),
            overlay,
            None,
            ModelBundle {
                decider: Arc::new(NoopDecider),
                speech: io.clone(),
                brain: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        (desktop, control)
    }

    fn chord(keys: &[&str]) -> Update {
        Update::Ready(Action::Key {
            chord: keys.iter().map(|key| (*key).into()).collect(),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn quartz_slow_motion_counts_net_backing_pixels_at_both_scales() {
        use deskdive::control::PauseCause;
        use std::time::Duration;
        use tokio::time::Instant;

        // #259b. Quartz reports integral point deltas, the monitor publishes
        // backing pixels using the scale of the display under the pointer.
        for scale in [1_u64, 2] {
            for hz in [45, 50, 55, 89] {
                let (desktop, owner) =
                    start(TextEntryEvidence::Clear, support::config(), false).await;
                owner.command("watch".into()).await.unwrap();
                let base = Instant::now();
                let motion = |us, pid, data, points: f64| {
                    desktop.io.input.push(InputEvent {
                        source: super::filter::event_source(pid, data, 123),
                        at: base + Duration::from_micros(us),
                        server_time_ms: None,
                        kind: InputKind::Motion {
                            dx: 0.,
                            dy: points * scale as f64,
                        },
                    })
                };
                motion(0, 0, 0, 6. / scale as f64);
                // Discard the previous displacement, cancel jitter, then
                // interleave two origins that must not advance the window.
                motion(250_000, 0, 0, -1.);
                motion(251_000, 0, 0, 1.);
                for i in 0..=6 / scale {
                    let us = 260_000 + i * scale * 1_000_000 / hz;
                    motion(us, 42, 123, -100.);
                    motion(us, 42, 0, 100.);
                    motion(us, 0, 0, 1.);
                    let state = owner.status().await.unwrap();
                    if i * scale < 6 {
                        assert_eq!(
                            state.state,
                            SessionState::Running,
                            "{scale}x at {hz} units/s"
                        );
                    } else {
                        assert_eq!(state.pause_cause, Some(PauseCause::PhysicalTakeover));
                    }
                }
                owner.stop().await.unwrap();
            }
        }
    }

    fn text_actions() -> [Update; 5] {
        [
            Update::Ready(Action::Text("draft".into())),
            chord(&["a"]),
            chord(&["Meta", "v"]),
            chord(&["Shift", "Insert"]),
            Update::SemanticAction {
                intent: "clipboard_paste".into(),
                target: "".into(),
                expected_effect: "inserted".into(),
            },
        ]
    }

    async fn submit(control: &ControlHandle, update: Update) -> ResultMsg {
        control
            .submit(support::envelope(&control.status().await.unwrap()), update)
            .await
            .unwrap()
    }

    fn unknown_focus() -> TextEntryEvidence {
        let foreground = || protected::Foreground {
            pid: 12,
            application: "Editor".into(),
            window_id: 42,
            window: 7,
        };
        let absent = protected::ax_attribute::<i32>(-25212, None);
        protected::merge_focus(foreground(), absent, absent, foreground())
    }

    #[tokio::test]
    async fn quartz_floor_blocks_text_and_both_paste_chords_even_with_optional_evidence_policy() {
        for (entry, reason) in [
            (TextEntryEvidence::Unavailable, "entry_evidence_required"),
            (unknown_focus(), "entry_evidence_required"),
            (TextEntryEvidence::Protected, "protected_entry"),
        ] {
            let (desktop, control) = start(entry, support::config(), true).await;
            for update in text_actions() {
                let result = submit(&control, update).await;
                assert!(
                    matches!(result, ResultMsg::Failed(ref value) if value == reason),
                    "{result:?}"
                );
                assert_eq!(control.status().await.unwrap().review_id, None);
            }
            assert!(desktop.io.applied.lock().unwrap().is_empty());
            control.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn protected_finding_survives_a_timeout_for_the_same_quartz_target() {
        let (desktop, control) = start(TextEntryEvidence::Protected, support::config(), true).await;
        assert!(matches!(
            submit(&control, chord(&["a"])).await,
            ResultMsg::Failed(ref reason) if reason == "protected_entry"
        ));
        *desktop.entry.lock().unwrap() = TextEntryEvidence::Unavailable;
        for update in text_actions() {
            let result = submit(&control, update).await;
            assert!(
                matches!(result, ResultMsg::Failed(ref reason) if reason == "protected_entry"),
                "{result:?}"
            );
        }
        assert!(desktop.io.applied.lock().unwrap().is_empty());
        // A newer matching clear sample can actually admit input again.
        *desktop.entry.lock().unwrap() = TextEntryEvidence::Clear;
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        let result = submit(&control, chord(&["b"])).await;
        assert!(
            matches!(
                result,
                ResultMsg::Executed { .. }
                    | ResultMsg::Verified(_)
                    | ResultMsg::AppliedUnverified { .. }
            ),
            "{result:?}"
        );
        assert!(matches!(
            desktop.io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Key { chord })] if chord == &["b"]
        ));
        control.stop().await.unwrap();
    }

    #[tokio::test]
    async fn unknown_focus_review_requires_opt_in_trusted_presentation_and_nonstrict_policy() {
        let mut config = support::config();
        config.unknown_text_focus = UnknownTextFocus::Confirm;
        for (entry, reason) in [
            (TextEntryEvidence::Unavailable, "entry_evidence_required"),
            (TextEntryEvidence::Protected, "protected_entry"),
        ] {
            let (desktop, control) = start(entry, config.clone(), true).await;
            let result = submit(&control, chord(&["a"])).await;
            assert!(
                matches!(result, ResultMsg::Failed(ref value) if value == reason),
                "{result:?}"
            );
            assert_eq!(control.status().await.unwrap().review_id, None);
            assert!(desktop.io.applied.lock().unwrap().is_empty());
            control.stop().await.unwrap();
        }
        let (desktop, control) = start(unknown_focus(), config.clone(), true).await;
        let result = submit(&control, chord(&["a"])).await;
        assert!(matches!(result, ResultMsg::Nack { .. }), "{result:?}");
        let status = control.status().await.unwrap();
        assert_eq!(status.state, SessionState::Reviewing);
        assert!(status.review_id.is_some());
        assert_eq!(
            desktop.io.last_review().details.application.as_deref(),
            Some("Editor")
        );
        assert!(desktop.io.applied.lock().unwrap().is_empty());
        control.stop().await.unwrap();

        let (desktop, control) = start(unknown_focus(), config.clone(), false).await;
        let result = submit(&control, chord(&["a"])).await;
        assert_eq!(result.wire_payload()["code"], "confirmation_unavailable");
        assert_eq!(control.status().await.unwrap().review_id, None);
        assert!(desktop.io.applied.lock().unwrap().is_empty());
        control.stop().await.unwrap();

        config.policy.require_verified_non_protected_entry = true;
        let (desktop, control) = start(unknown_focus(), config, true).await;
        let result = submit(&control, chord(&["a"])).await;
        assert!(
            matches!(result, ResultMsg::Failed(ref reason) if reason == "entry_evidence_required"),
            "{result:?}"
        );
        assert_eq!(control.status().await.unwrap().review_id, None);
        assert!(desktop.io.applied.lock().unwrap().is_empty());
        control.stop().await.unwrap();
    }
}

// Inspect actual capture entry points as well as their callees. This portable
// audit catches an AX dependency reintroduced into normal or passive captures.
fn function_body<'a>(source: &'a str, signature: &str) -> &'a str {
    let (_, rest) = source.split_once(signature).expect(signature);
    let start = rest.find('{').expect(signature);
    let mut depth = 0;
    for (end, ch) in rest[start..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &rest[start..=start + end];
                }
            }
            _ => {}
        }
    }
    panic!("unclosed function {signature}");
}

const MAC_DRIVER: &str = include_str!("../src/desktop/macos.rs");
const MAC_SCREEN: &str = include_str!("../src/desktop/macos/screen.rs");
const DRIVER: &str = include_str!("../src/desktop/driver.rs");

#[test]
fn quartz_native_paths_use_retained_strokes_and_the_repeat_aware_f8_latch() {
    let prepare = function_body(MAC_DRIVER, "fn prepare_key(");
    let (down, up) = prepare.split_once("} else {").unwrap();
    assert!(down.contains("keycode(key)"));
    assert!(up.contains("self.keys.release(key, Err).err()"));
    assert!(!up.contains("keycode("));
    let post = function_body(MAC_DRIVER, "fn key(&self,");
    assert!(post.contains("stroke.code"));
    assert!(post.contains("Event::FlagsChanged"));
    assert!(post.contains(".send_key(key, stroke, pressed,"));
    assert!(post.contains("event.set_flags(flags)"));
    let classify = function_body(
        include_str!("../src/desktop/macos/monitor.rs"),
        "fn classify(",
    );
    assert!(classify.contains("Field::EVENT_SOURCE_UNIX_PROCESS_ID"));
    assert!(classify.contains("Field::EVENT_SOURCE_USER_DATA"));
    assert!(classify.contains("Field::KEYBOARD_EVENT_AUTOREPEAT"));
    assert!(classify.contains("code == KeyCode::F8"));
    assert!(classify.contains("f8.edge(source, matches!(kind, KeyDown), repeat)"));
}

#[test]
fn capture_path_has_no_ax_focus_reads() {
    let (screen, _) = MAC_SCREEN.split_once("#[cfg(test)]").unwrap();
    for source in [
        function_body(DRIVER, "fn observe_inner("),
        function_body(MAC_DRIVER, "fn monitors(&self)"),
        function_body(MAC_DRIVER, "fn capture(&self,"),
        function_body(MAC_DRIVER, "fn active_window("),
        function_body(MAC_DRIVER, "fn probe_app_exclusion("),
        function_body(MAC_DRIVER, "fn pointer(&self)"),
        screen,
        include_str!("../src/desktop/macos/screenshot.m"),
    ] {
        let code = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "AXUIElement",
            "AXFocused",
            "accessibility::",
            "text_entry_evidence(",
            "focused_entry(",
            "is_protected_input_active(",
        ] {
            assert!(!code.contains(forbidden), "capture depends on {forbidden}");
        }
    }
    assert!(
        function_body(MAC_DRIVER, "async fn text_entry_evidence(")
            .contains("semantic::ax::text_entry")
    );
    assert!(
        function_body(MAC_SCREEN, "fn active_window(")
            .contains("front_window(screens, apps, None, true)")
    );
}

#[test]
fn ax_worker_retains_native_capacity_until_the_query_really_returns() {
    let ax = include_str!("../src/desktop/semantic/ax.rs");
    assert!(ax.contains("static SNAPSHOT: Mutex<()>"));
    assert!(ax.contains("static ENTRY: Mutex<()>"));
    let native = function_body(ax, "async fn native<");
    assert!(native.contains(".try_lock()"));
    assert!(native.contains("std::thread::Builder::new()"));
    assert!(!native.contains("spawn_blocking"));
    let (query, rest) = native.split_once("let sample = query();").unwrap();
    assert!(!query.contains("drop(guard)"));
    assert!(rest.find("drop(guard)").unwrap() < rest.find("reply.send(sample)").unwrap());
    assert!(function_body(ax, "fn snapshot<'a>(").contains("native(&SNAPSHOT,"));
    assert!(function_body(ax, "fn focused_entry(").contains("native(&ENTRY,"));
    let entry = function_body(ax, "async fn text_entry(");
    assert!(entry.contains(".run(STATELESS_TIMEOUT,"));
    assert!(entry.contains("native(&ENTRY,"));
    assert!(entry.contains("unwrap_or(TextEntryEvidence::Unavailable)"));
}

#[test]
fn exclusion_proof_uses_all_native_windows_and_full_source_before_publication() {
    let probe = function_body(MAC_SCREEN, "fn app_coverage(");
    assert!(probe.contains("kCGWindowListOptionOnScreenOnly"));
    assert!(probe.contains("source.contains(s.pixels.x, s.pixels.y)"));
    assert!(probe.contains("s.points.is_intersects(&rect)"));
    assert!(probe.contains("kCGWindowOwnerPID"));
    assert!(probe.contains("bundle_id("));
    for forbidden in [
        "kCGWindowName",
        "kCGWindowOwnerName",
        "kCGWindowLayer",
        "kCGWindowListExcludeDesktopElements",
    ] {
        assert!(
            !probe.contains(forbidden),
            "coverage filters out native windows using {forbidden}"
        );
    }
    let coverage = function_body(MAC_SCREEN, "fn window_coverage(");
    assert!(coverage.contains("intersects == Some(false)"));
    assert!(coverage.contains("intersects.is_none()"));
    assert!(coverage.contains("_ => AppCoverage::Uncertain"));
    let observe = function_body(DRIVER, "fn observe_inner(");
    let (first, second) = observe.split_once("coverage()?;").unwrap();
    assert!(!first.contains("driver.capture(bounds)"));
    let (capture, publish) = second.split_once("coverage()?;").unwrap();
    assert!(capture.contains("driver.capture(bounds)"));
    assert!(
        capture.contains("driver.active_window(apps)") || capture.contains(".active_window(apps)")
    );
    assert!(capture.contains("semantic::app_excluded"));
    assert!(!capture.contains("core.sequence.fetch_add"));
    assert!(publish.contains("if !publish"));
    assert!(publish.contains("core.sequence.fetch_add"));
}

#[test]
fn mixed_dpi_sources_and_application_ids_preserve_exclusion_boundaries() {
    use deskdive::desktop::{AppCoverage, CheckResult, CoordinateMapper, MonitorInfo, semantic};
    let monitors = vec![
        MonitorInfo {
            id: "retina".into(),
            bounds: r(-2880, 0, 2880, 1800),
            primary: false,
            scale_factor: 2.,
            work_area: None,
        },
        MonitorInfo {
            id: "standard".into(),
            bounds: r(0, 0, 1440, 900),
            primary: true,
            scale_factor: 1.,
            work_area: None,
        },
    ];
    let mapper = CoordinateMapper::new(monitors.clone()).unwrap();
    assert_eq!(mapper.bounds(None).unwrap(), r(-2880, 0, 4320, 1800));
    for monitor in &monitors {
        assert_eq!(mapper.bounds(Some(&monitor.id)).unwrap(), monitor.bounds);
        assert_eq!(monitor.logical_bounds(), r(0, 0, 1440, 900));
    }
    assert!(!monitors[0].bounds.contains(0, 0));
    assert!(monitors[1].bounds.contains(0, 0));
    let excluded = [" Com.Example.Private ".into()];
    assert!(!semantic::app_excluded::<String>(&[], || panic!(
        "empty policy queried identity"
    )));
    for owner in [None, Some(""), Some(" "), Some("com.example.PRIVATE")] {
        assert!(semantic::app_excluded(&excluded, || owner));
    }
    assert!(!semantic::app_excluded(&excluded, || Some(
        "com.example.private2"
    )));
    assert_eq!(
        CheckResult::from(AppCoverage::Excluded),
        CheckResult::Changed
    );
    assert_eq!(
        CheckResult::from(AppCoverage::Uncertain),
        CheckResult::Unavailable
    );
    assert_eq!(
        CheckResult::from(AppCoverage::Covered),
        CheckResult::Matched
    );
}

#[test]
fn native_release_profile_preserves_the_stripped_footprint_contract() {
    let profile = toml::from_str::<toml::Value>(include_str!("../Cargo.toml")).unwrap();
    let release = &profile["profile"]["release"];
    assert_eq!(release["strip"].as_str(), Some("symbols"));
    assert_eq!(release["opt-level"].as_str(), Some("s"));
    assert_eq!(release["lto"].as_str(), Some("fat"));
    assert_eq!(release["panic"].as_str(), Some("unwind"));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires a logged-in macOS AppKit session and Xcode command line tools"]
fn native_input_client_fixture() {
    use std::process::Command;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("ime_input");
    assert!(
        Command::new("xcrun")
            .args([
                "clang",
                "-fobjc-arc",
                "-fblocks",
                "-framework",
                "AppKit",
                "-framework",
                "Foundation",
                "tests/fixtures/ime_input.m",
                "-o"
            ])
            .arg(&bin)
            .status()
            .unwrap()
            .success()
    );
    assert!(Command::new(bin).status().unwrap().success());
}

#[cfg(target_os = "macos")]
mod native_runtime {
    use super::*;
    use core_graphics::{
        display::{CGDisplay, CGPoint, CGRect, CGSize},
        event::{
            CGEvent, CGEventFlags as Flags, CGEventTap, CGEventTapLocation as Tap,
            CGEventTapOptions, CGEventTapPlacement, CGEventType as Event, CGMouseButton as Button,
            CallbackResult, EventField as Field, KeyCode,
        },
        event_source::{CGEventSource, CGEventSourceStateID as Source},
    };
    use deskdive::{
        control::{
            Action, HeldGroup, HeldInput, HeldKeys, Modifier, PauseCause, SessionState, Update,
            start_control,
        },
        desktop::{
            AppCoverage, CaptureRequest, CheckResult, DesktopBackend, EntryState, F8Edge,
            InputEvent, InputKind, InterventionSource, MacDesktop, MouseButton, NormPoint,
            Observation, ObservationRef, Primitive, SurfaceEvidence, TargetBinding,
            semantic::{self, SemanticCoordinator, SemanticProvider, SnapshotLimits},
        },
        models::{ModelBundle, NoopDecider},
        overlay::NoopOverlay,
        subprocess::STATELESS_TIMEOUT,
    };
    use futures::{StreamExt, stream::BoxStream};
    use std::{
        ffi::c_void,
        fs,
        io::{BufRead, BufReader, Read, Write},
        num::NonZeroU64,
        path::Path,
        process::{Child, Command, Stdio},
        sync::{
            Arc, OnceLock,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };
    use tokio::time::{Instant, sleep, timeout};

    const BUNDLE_ID: &str = "com.deskdive.w38.fixture";
    const LIMITS: SnapshotLimits = SnapshotLimits {
        nodes: 64,
        depth: 8,
        string_bytes: 4096,
        timeout: STATELESS_TIMEOUT,
    };

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(source: Source, key: u16) -> bool;
        fn CGEventSourceButtonState(source: Source, button: Button) -> bool;
    }

    // A disposable Aqua target with an untitled, ordinary layer-zero window.
    // The same executable runs from inside a bundle or as a standalone process.
    // No installed app, real document, clipboard or password is required.
    const WINDOW_FIXTURE: &str = r#"
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <dispatch/dispatch.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>

int main(int argc, const char **argv) {
    @autoreleasepool {
        if (argc != 3) return 2;
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        [app finishLaunching];
        NSScreen *screen = nil;
        for (NSScreen *candidate in NSScreen.screens) {
            if ([candidate.deviceDescription[@"NSScreenNumber"] unsignedIntValue]
                == strtoul(argv[1], NULL, 10)) {
                screen = candidate;
                break;
            }
        }
        if (!screen) return 3;
        NSRect visible = screen.visibleFrame;
        __attribute__((objc_precise_lifetime)) NSWindow *window = [[NSWindow alloc]
            initWithContentRect:NSMakeRect(0, 0, 320, 220)
                      styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
                        backing:NSBackingStoreBuffered defer:NO screen:screen];
        [window setFrameOrigin:NSMakePoint(floor(visible.origin.x + 40),
                                          floor(visible.origin.y + 40))];
        window.title = @"";
        NSView *field;
        if (strcmp(argv[2], "secure") == 0) {
            field = [[NSSecureTextField alloc] initWithFrame:NSMakeRect(20, 20, 280, 28)];
        } else {
            field = [[NSTextView alloc] initWithFrame:NSMakeRect(20, 20, 280, 55)];
        }
        [window.contentView addSubview:field];
        [window makeKeyAndOrderFront:nil];
        if (![window makeFirstResponder:field]) return 6;
        [app activateIgnoringOtherApps:YES];
        if (strcmp(argv[2], "churn") == 0) {
            // Do not disturb the initial observation until Rust has pinned it.
            window.styleMask |= NSWindowStyleMaskResizable;
            window.collectionBehavior = NSWindowCollectionBehaviorFullScreenPrimary;
            __block unsigned spaces = 0;
            [NSWorkspace.sharedWorkspace.notificationCenter
                addObserverForName:NSWorkspaceActiveSpaceDidChangeNotification object:nil
                queue:NSOperationQueue.mainQueue
                usingBlock:^(NSNotification *note) { ++spaces; }];
            [NSNotificationCenter.defaultCenter
                addObserverForName:NSWindowDidEnterFullScreenNotification object:window queue:nil
                usingBlock:^(NSNotification *note) {
                    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 500 * NSEC_PER_MSEC),
                        dispatch_get_main_queue(), ^{ [window toggleFullScreen:nil]; });
                }];
            [NSNotificationCenter.defaultCenter
                addObserverForName:NSWindowDidExitFullScreenNotification object:window queue:nil
                usingBlock:^(NSNotification *note) {
                    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 500 * NSEC_PER_MSEC),
                        dispatch_get_main_queue(), ^{ exit(spaces >= 2 ? 0 : 7); });
                }];
            dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                if (getchar() != 'g') exit(8);
                dispatch_async(dispatch_get_main_queue(), ^{
                    for (int i = 0; i < 32; ++i) {
                        [window orderOut:nil];
                        [window setFrameOrigin:NSMakePoint(visible.origin.x + 60 + i,
                                                           visible.origin.y + 60)];
                        [window makeKeyAndOrderFront:nil];
                    }
                    [window toggleFullScreen:nil];
                });
            });
        }
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 400 * NSEC_PER_MSEC),
                       dispatch_get_main_queue(), ^{
            // Attest the native untitled window, not just its AppKit object.
            NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(
                kCGWindowListOptionOnScreenOnly, kCGNullWindowID));
            for (NSDictionary *info in windows) {
                if ([info[(__bridge id)kCGWindowNumber] integerValue] != window.windowNumber) continue;
                if ([info[(__bridge id)kCGWindowLayer] intValue] != 0 ||
                    [info[(__bridge id)kCGWindowName] length] != 0 ||
                    [info[(__bridge id)kCGWindowOwnerPID] intValue] != NSProcessInfo.processInfo.processIdentifier) {
                    exit(4);
                }
                NSString *bundle = [NSRunningApplication
                    runningApplicationWithProcessIdentifier:NSProcessInfo.processInfo.processIdentifier].bundleIdentifier;
                printf("%ld %s\n", (long)window.windowNumber, bundle.UTF8String ?: "-");
                fflush(stdout);
                return;
            }
            exit(5);
        });
        [app run];
    }
    return 0;
}
"#;

    struct ChildProcess(Child);

    impl Drop for ChildProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    struct Window {
        process: ChildProcess,
        id: String,
        display: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("window.m");
            let standalone = dir.path().join("W38Fixture");
            fs::write(&source, WINDOW_FIXTURE).unwrap();
            assert!(
                Command::new("xcrun")
                    .args([
                        "clang",
                        "-fobjc-arc",
                        "-fblocks",
                        "-framework",
                        "AppKit",
                        "-framework",
                        "CoreGraphics"
                    ])
                    .arg(source)
                    .arg("-o")
                    .arg(&standalone)
                    .status()
                    .unwrap()
                    .success()
            );
            let contents = dir.path().join("W38Fixture.app/Contents");
            fs::create_dir_all(contents.join("MacOS")).unwrap();
            fs::copy(&standalone, contents.join("MacOS/W38Fixture")).unwrap();
            fs::write(
                contents.join("Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>W38Fixture</string>
<key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>
<key>CFBundleName</key><string>W38Fixture</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
</dict></plist>"#
                ),
            )
            .unwrap();
            Self { dir }
        }

        fn launch(&self, display: &str, bundled: bool, secure: bool) -> Window {
            self.launch_mode(display, bundled, if secure { "secure" } else { "plain" })
        }

        fn launch_mode(&self, display: &str, bundled: bool, mode: &str) -> Window {
            let executable = if bundled {
                "W38Fixture.app/Contents/MacOS/W38Fixture"
            } else {
                "W38Fixture"
            };
            let mut process = ChildProcess(
                Command::new(self.dir.path().join(executable))
                    .args([display, mode])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let stdout = process.0.stdout.take().unwrap();
            let (send, ready) = mpsc::channel();
            thread::spawn(move || {
                let mut line = String::new();
                let _ = send.send(BufReader::new(stdout).read_line(&mut line).map(|_| line));
            });
            let line = ready
                .recv_timeout(Duration::from_secs(5))
                .expect("Aqua fixture ready")
                .unwrap();
            let (id, owner) = line
                .trim()
                .split_once(' ')
                .expect("native window ID and bundle ID");
            assert!(id.parse::<u32>().is_ok_and(|id| id != 0));
            assert_eq!(owner, if bundled { BUNDLE_ID } else { "-" });
            Window {
                process,
                id: id.into(),
                display: display.into(),
            }
        }

        fn primary(&self, secure: bool) -> Window {
            self.launch(&CGDisplay::main().id.to_string(), true, secure)
        }
    }

    fn desktop() -> MacDesktop {
        let desktop = MacDesktop::new().expect("logged-in Aqua session");
        let caps = desktop.capabilities();
        assert!(caps.capture, "Screen Recording permission is required");
        assert!(caps.capture_exclusion);
        assert!(caps.input_injection, "Accessibility permission is required");
        assert!(
            caps.physical_input_monitoring,
            "Input Monitoring permission is required"
        );
        let intervention = caps.intervention.expect("verified Quartz event tap");
        assert_eq!(intervention.source, InterventionSource::QuartzEventTap);
        assert_eq!(
            intervention.relinquishment_bound,
            Duration::from_millis(100)
        );
        assert!(!caps.keyboard_confirmation);
        assert!(desktop.supports_hold());
        desktop
    }

    fn request(display: Option<&str>) -> CaptureRequest {
        CaptureRequest {
            monitor_id: display.map(str::to_owned),
            max_size: Some((320, 240)),
        }
    }

    async fn focused_frame(desktop: &MacDesktop, id: &str, display: &str) -> Observation {
        timeout(Duration::from_secs(4), async {
            loop {
                let frame = desktop.observe(request(Some(display))).await.unwrap();
                if frame
                    .active_window
                    .as_ref()
                    .is_some_and(|window| window.id == id)
                {
                    assert_eq!(frame.active_window.as_ref().unwrap().title, "");
                    return frame;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("fixture must be the actual Quartz foreground window")
    }

    fn coordinator() -> SemanticCoordinator {
        assert!(unsafe { AXIsProcessTrusted() } != 0, "AX trust is required");
        semantic::platform(Instant::now()).expect("live AX provider")
    }

    async fn assert_clear_entry(coordinator: &SemanticCoordinator, id: &str) {
        let entry = coordinator
            .focused_entry()
            .await
            .expect("independent AX entry worker");
        assert_eq!(entry.sample.state, EntryState::Clear, "{entry:?}");
        assert_eq!(entry.window.unwrap().id, id);
    }

    fn target(desktop: &MacDesktop, frame: &Observation) -> TargetBinding {
        let binding = desktop.binding().reference;
        let foreground = desktop
            .window_identity(frame)
            .expect("native window identity");
        TargetBinding {
            observation: ObservationRef {
                surface_id: binding.surface_id,
                observation_id: NonZeroU64::new(frame.observation_id).unwrap(),
            },
            evidence: SurfaceEvidence {
                binding,
                topology_revision: 1,
                layout_revision: desktop.layout_revision(frame.observation_id).unwrap_or(1),
                source_revision: desktop.source_revision(frame.observation_id),
                hit: None,
                foreground: Some(foreground),
                geometry: Some(
                    desktop
                        .window_geometry(frame.observation_id)
                        .expect("native window geometry"),
                ),
            },
            anchor: None,
        }
    }

    // Release the driver ledger on assertion failure as well as on success.
    struct ReleaseInputs(MacDesktop);

    impl Drop for ReleaseInputs {
        fn drop(&mut self) {
            // The native Driver release future performs synchronous cleanup.
            let _ = futures::FutureExt::now_or_never(self.0.release_all_inputs());
        }
    }

    #[derive(Debug)]
    struct Edge {
        at: Instant,
        kind: Event,
        code: u16,
        flags: Flags,
        source: InputSource,
        repeat: bool,
    }

    struct Trace {
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
        received: mpsc::Receiver<Result<Edge, &'static str>>,
    }

    impl Trace {
        fn install() -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let (send, received) = mpsc::channel();
            let (ready, installed) = mpsc::channel();
            let thread = thread::spawn(move || {
                let marker = 0x4453_4b44_0000_0000 | i64::from(std::process::id());
                let result = CGEventTap::with_enabled(
                    Tap::AnnotatedSession,
                    CGEventTapPlacement::HeadInsertEventTap,
                    CGEventTapOptions::ListenOnly,
                    vec![
                        Event::KeyDown,
                        Event::KeyUp,
                        Event::FlagsChanged,
                        Event::LeftMouseDown,
                        Event::LeftMouseUp,
                        Event::LeftMouseDragged,
                    ],
                    |_, kind, event| {
                        if matches!(
                            kind,
                            Event::TapDisabledByTimeout | Event::TapDisabledByUserInput
                        ) {
                            let _ = send.send(Err("measurement tap disabled"));
                            stopped.store(true, Ordering::Release);
                            return CallbackResult::Keep;
                        }
                        let source = filter::event_source(
                            event.get_integer_value_field(Field::EVENT_SOURCE_UNIX_PROCESS_ID),
                            event.get_integer_value_field(Field::EVENT_SOURCE_USER_DATA),
                            marker,
                        );
                        let code =
                            event.get_integer_value_field(Field::KEYBOARD_EVENT_KEYCODE) as u16;
                        let physical_control = source == InputSource::Physical
                            && matches!(kind, Event::KeyDown | Event::KeyUp)
                            && matches!(code, KeyCode::ESCAPE | KeyCode::F8);
                        // Only our fixture's synthetic edges and physical F8/Escape
                        // are retained. Do not record other physical key identities.
                        if source == InputSource::Synthetic || physical_control {
                            let _ = send.send(Ok(Edge {
                                at: Instant::now(),
                                kind,
                                code,
                                flags: event.get_flags(),
                                source,
                                repeat: matches!(kind, Event::KeyDown)
                                    && event
                                        .get_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT)
                                        != 0,
                            }));
                        }
                        CallbackResult::Keep
                    },
                    || {
                        let _ = ready.send(());
                        while !stopped.load(Ordering::Acquire) {
                            unsafe {
                                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 1);
                            }
                        }
                    },
                );
                assert!(result.is_ok(), "CGEventTapCreate for measurement");
            });
            installed
                .recv_timeout(Duration::from_secs(3))
                .expect("measurement tap installed");
            Self {
                stop,
                thread: Some(thread),
                received,
            }
        }

        fn next(&self, deadline: Duration) -> Edge {
            self.received
                .recv_timeout(deadline)
                .expect("native Quartz edge")
                .unwrap()
        }

        fn transition(&self, deadline: Duration) -> Edge {
            let until = Instant::now() + deadline;
            loop {
                let edge = self.next(until.saturating_duration_since(Instant::now()));
                if !edge.repeat {
                    return edge;
                }
                assert!(Instant::now() < until, "only autorepeat samples received");
            }
        }

        fn key(&self, kind: Event, code: u16, flags: Flags) -> Instant {
            let edge = self.transition(Duration::from_secs(2));
            assert_eq!(edge.source, InputSource::Synthetic, "{edge:?}");
            assert_eq!(edge.kind as u32, kind as u32, "{edge:?}");
            assert_eq!(edge.code, code, "{edge:?}");
            let modifiers = Flags::CGEventFlagShift
                | Flags::CGEventFlagControl
                | Flags::CGEventFlagCommand
                | Flags::CGEventFlagAlternate;
            assert_eq!(edge.flags & modifiers, flags, "{edge:?}");
            edge.at
        }

        fn button(&self, kind: Event) -> Instant {
            let edge = self.transition(Duration::from_secs(2));
            assert_eq!(edge.source, InputSource::Synthetic, "{edge:?}");
            assert_eq!(edge.kind as u32, kind as u32, "{edge:?}");
            edge.at
        }
    }

    impl Drop for Trace {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.thread.take().unwrap().join().unwrap();
        }
    }

    async fn hold_arrows(desktop: &MacDesktop, frame: &Observation, trace: &Trace) {
        let binding = target(desktop, frame);
        assert_eq!(desktop.preflight(&binding).await, CheckResult::Matched);
        desktop
            .press_group(
                HeldGroup::Keys {
                    keys: HeldKeys::Two(["Left".into(), "Right".into()]),
                    modifier: Some(Modifier::Shift),
                },
                binding,
                Default::default(),
            )
            .await
            .unwrap();
        let shift = Flags::CGEventFlagShift;
        trace.key(Event::FlagsChanged, KeyCode::SHIFT, shift);
        trace.key(Event::KeyDown, KeyCode::LEFT_ARROW, shift);
        trace.key(Event::KeyDown, KeyCode::RIGHT_ARROW, shift);
        assert_eq!(
            desktop.held_inputs().unwrap().unresolved,
            [
                HeldInput::Key("shift".into()),
                HeldInput::Key("Left".into()),
                HeldInput::Key("Right".into()),
            ]
        );
    }

    fn arrow_ups(trace: &Trace) -> Instant {
        let shift = Flags::CGEventFlagShift;
        trace.key(Event::KeyUp, KeyCode::RIGHT_ARROW, shift);
        trace.key(Event::KeyUp, KeyCode::LEFT_ARROW, shift);
        trace.key(Event::FlagsChanged, KeyCode::SHIFT, Flags::empty())
    }

    #[tokio::test]
    #[ignore = "requires isolated Aqua with full-screen Spaces, Screen Recording and Accessibility"]
    async fn native_window_and_space_churn_invalidates_old_geometry() {
        let fixture = Fixture::new();
        let mut window = fixture.launch_mode(&CGDisplay::main().id.to_string(), true, "churn");
        let desktop = desktop();
        let frame = focused_frame(&desktop, &window.id, &window.display).await;
        let pin = target(&desktop, &frame);
        assert_eq!(desktop.preflight(&pin).await, CheckResult::Matched);
        let child = &mut window.process.0;
        child.stdin.take().unwrap().write_all(b"g").unwrap();
        let mut changed = false;
        timeout(Duration::from_secs(15), async {
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(
                        status.success(),
                        "expected two active Space changes: {status}"
                    );
                    break;
                }
                let result = desktop.preflight(&pin).await;
                if changed {
                    assert_ne!(
                        result,
                        CheckResult::Matched,
                        "stale geometry became actionable"
                    );
                }
                changed |= result == CheckResult::Changed;
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("full-screen Space transition did not settle");
        assert!(
            changed,
            "no geometry change seen while the fixture was alive"
        );
        assert_ne!(desktop.preflight(&pin).await, CheckResult::Matched);
        assert!(desktop.held_inputs().unwrap().clear());
        let replacement = fixture.primary(false);
        let fresh = focused_frame(&desktop, &replacement.id, &replacement.display).await;
        assert_eq!(
            desktop.preflight(&target(&desktop, &fresh)).await,
            CheckResult::Matched
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Aqua, Screen Recording, Accessibility and Input Monitoring"]
    async fn native_quartz_motion_burst_1500_ms_keeps_tap_responsive() {
        let fixture = Fixture::new();
        let window = fixture.primary(false);
        let desktop = desktop();
        let frame = focused_frame(&desktop, &window.id, &window.display).await;
        let scale = frame
            .monitors
            .iter()
            .find(|m| m.primary)
            .unwrap()
            .scale_factor;
        let marker = 0x4453_4b44_0000_0000 | i64::from(std::process::id());
        let source = CGEventSource::new(Source::Private).unwrap();
        let saved = CGEvent::new(source.clone()).unwrap().location();
        struct Restore(CGEvent);
        impl Drop for Restore {
            fn drop(&mut self) {
                self.0.post(Tap::HID);
            }
        }
        let restore =
            CGEvent::new_mouse_event(source.clone(), Event::MouseMoved, saved, Button::Left)
                .unwrap();
        restore.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, marker);
        let _restore = Restore(restore);
        let mut events = desktop.events();
        // Establish a known starting point before measuring one-point deltas.
        let initial = CGEvent::new_mouse_event(
            source.clone(),
            Event::MouseMoved,
            CGPoint::new(120., 140.),
            Button::Left,
        )
        .unwrap();
        initial.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, marker);
        initial.post(Tap::HID);
        let first = timeout(Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.source, InputSource::Synthetic);
        assert!(matches!(first.kind, InputKind::Motion { .. }));
        let start = Instant::now();
        // 750 reports at 500 Hz exceed the tap's entire queue. Drain while
        // producing so loss, a disabled tap or a stalled reader fails the probe.
        let send = async {
            for i in 0..750 {
                tokio::time::sleep_until(start + Duration::from_millis(2 * i)).await;
                let dx = if i % 2 == 0 { 1 } else { -1 };
                let p = CGPoint::new(if dx == 1 { 121. } else { 120. }, 140.);
                let event =
                    CGEvent::new_mouse_event(source.clone(), Event::MouseMoved, p, Button::Left)
                        .unwrap();
                event.set_flags(Flags::CGEventFlagNonCoalesced);
                event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, marker);
                event.set_integer_value_field(Field::MOUSE_EVENT_DELTA_X, dx);
                event.set_integer_value_field(Field::MOUSE_EVENT_DELTA_Y, 0);
                event.post(Tap::HID);
            }
            tokio::time::sleep_until(start + Duration::from_millis(1500)).await;
        };
        let drain = async {
            for i in 0..750 {
                let sample = events
                    .next()
                    .await
                    .expect("tap ended during burst")
                    .unwrap();
                assert_eq!(sample.source, InputSource::Synthetic);
                assert!(!sample.source.may_interrupt(true));
                let dx = if i % 2 == 0 { scale } else { -scale };
                assert_eq!(sample.kind, InputKind::Motion { dx, dy: 0. });
            }
        };
        timeout(Duration::from_secs(3), async { tokio::join!(send, drain) })
            .await
            .expect("Quartz burst did not drain");
        eprintln!("750 tagged Quartz reports in {:?}", start.elapsed());
        assert!(desktop.held_inputs().unwrap().clear());
    }

    #[tokio::test]
    #[ignore = "Stage 9: Aqua, Screen Recording, Accessibility, Input Monitoring"]
    async fn native_quartz_hold_and_clone_release_keep_keycodes_and_modifier_transitions() {
        let fixture = Fixture::new();
        let window = fixture.primary(false);
        let desktop = desktop();
        let _cleanup = ReleaseInputs(desktop.clone());
        let frame = focused_frame(&desktop, &window.id, &window.display).await;
        let trace = Trace::install();
        hold_arrows(&desktop, &frame, &trace).await;
        desktop.clone().release_all_inputs().await.unwrap();
        arrow_ups(&trace);
        assert!(desktop.held_inputs().unwrap().clear());
        desktop.release_all_inputs().await.unwrap();
        assert!(matches!(
            trace.received.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));

        desktop
            .apply(
                frame.observation_id,
                Primitive::Key {
                    chord: vec!["Ctrl".into(), "Shift".into(), "Left".into()],
                },
                Default::default(),
            )
            .await
            .unwrap();
        let ctrl = Flags::CGEventFlagControl;
        let both = ctrl | Flags::CGEventFlagShift;
        trace.key(Event::FlagsChanged, KeyCode::CONTROL, ctrl);
        trace.key(Event::FlagsChanged, KeyCode::SHIFT, both);
        trace.key(Event::KeyDown, KeyCode::LEFT_ARROW, both);
        trace.key(Event::KeyUp, KeyCode::LEFT_ARROW, both);
        trace.key(Event::FlagsChanged, KeyCode::SHIFT, ctrl);
        trace.key(Event::FlagsChanged, KeyCode::CONTROL, Flags::empty());
        assert!(desktop.held_inputs().unwrap().clear());
    }

    #[tokio::test]
    #[ignore = "Stage 9: real physical F8 key, Aqua and Input Monitoring/Accessibility"]
    async fn native_quartz_f8_requires_physical_down_and_up() {
        let fixture = Fixture::new();
        let window = fixture.primary(false);
        let desktop = desktop();
        let _cleanup = ReleaseInputs(desktop.clone());
        let frame = focused_frame(&desktop, &window.id, &window.display).await;
        let trace = Trace::install();
        let mut events = desktop.events();
        let synthetic_f8 = || {
            desktop.apply(
                frame.observation_id,
                Primitive::Key {
                    chord: vec!["F8".into()],
                },
                Default::default(),
            )
        };
        synthetic_f8().await.unwrap();
        trace.key(Event::KeyDown, KeyCode::F8, Flags::empty());
        trace.key(Event::KeyUp, KeyCode::F8, Flags::empty());
        assert!(
            timeout(Duration::from_millis(150), f8_edge(&mut events))
                .await
                .is_err()
        );
        eprintln!("Press and hold the physical F8 (Fn+F8 if needed) until prompted to release.");
        let (down, event) = timeout(Duration::from_secs(30), f8_edge(&mut events))
            .await
            .expect("physical F8 down");
        assert_eq!(down, F8Edge::Down);
        assert_eq!(event.source, InputSource::Physical);
        let raw_down = trace.next(Duration::from_secs(2));
        assert_eq!(raw_down.source, InputSource::Physical);
        assert!(
            matches!(raw_down.kind, Event::KeyDown)
                && raw_down.code == KeyCode::F8
                && !raw_down.repeat
        );
        // The posted up of our own F8 must not retire the human's hold.
        synthetic_f8().await.unwrap();
        assert!(
            timeout(Duration::from_millis(800), f8_edge(&mut events))
                .await
                .is_err()
        );
        eprintln!("Release the physical F8 key now.");
        let (up, event) = timeout(Duration::from_secs(15), f8_edge(&mut events))
            .await
            .expect("physical F8 up");
        assert_eq!(up, F8Edge::Up);
        assert_eq!(event.source, InputSource::Physical);
        let mut repeats = 0;
        let mut synthetic = Vec::new();
        loop {
            let edge = trace.next(Duration::from_secs(2));
            assert_eq!(edge.code, KeyCode::F8, "{edge:?}");
            match edge.source {
                InputSource::Physical if matches!(edge.kind, Event::KeyUp) => break,
                InputSource::Physical => {
                    assert!(
                        matches!(edge.kind, Event::KeyDown) && edge.repeat,
                        "{edge:?}"
                    );
                    repeats += 1;
                }
                InputSource::Synthetic => synthetic.push(edge.kind as u32),
                InputSource::ExternalInjected => panic!("unexpected F8 origin"),
            }
        }
        assert_eq!(synthetic, [Event::KeyDown as u32, Event::KeyUp as u32]);
        eprintln!("Physical F8 hold: {repeats} Quartz autorepeat samples observed");
    }

    async fn f8_edge(
        events: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) -> (F8Edge, InputEvent) {
        loop {
            let event = events.next().await.expect("Quartz monitor EOF").unwrap();
            if let Some(edge) = event.f8_edge(true) {
                return (edge, event);
            }
            assert!(!matches!(&event.kind, InputKind::Key { key, .. } if key == "F8"));
        }
    }

    #[tokio::test]
    #[ignore = "Stage 9: Aqua and real AX secure field"]
    async fn native_ax_secure_field_blocks_real_text_dispatch() {
        let fixture = Fixture::new();
        let window = fixture.primary(true);
        let desktop = desktop();
        let _cleanup = ReleaseInputs(desktop.clone());
        let frame = focused_frame(&desktop, &window.id, &window.display).await;
        let entry = coordinator().focused_entry().await.unwrap();
        assert_eq!(entry.sample.state, EntryState::Protected, "{entry:?}");
        assert_eq!(
            desktop.text_entry_evidence().await.unwrap(),
            TextEntryEvidence::Protected
        );
        for primitive in [
            Primitive::Text("fixture".into()),
            Primitive::Key {
                chord: vec!["a".into()],
            },
        ] {
            assert!(matches!(
                desktop.apply(frame.observation_id, primitive, Default::default()).await,
                Err(DesktopError::Unavailable(reason)) if reason.contains("Protected")
            ));
            assert!(desktop.held_inputs().unwrap().clear());
        }
    }

    #[test]
    fn quartz_mixed_dpi_intersections_are_in_points_before_pixel_cropping() {
        // A 1x window at x=1500 is physically on the right of a 2x display.
        // Intersecting it with the Retina backing pixels would falsely exclude
        // that display. The full-source audit above pins the native predicate.
        let rect = |x, y, w, h| CGRect::new(&CGPoint::new(x, y), &CGSize::new(w, h));
        let retina = rect(0., 0., 1440., 900.);
        let standard = rect(1440., -100., 1440., 900.);
        let window = rect(1500., 20., 100., 60.);
        assert!(!retina.is_intersects(&window));
        assert!(standard.is_intersects(&window));
        assert!(rect(0., 0., 2880., 1800.).is_intersects(&window));
        let spanning = rect(1439., 20., 2., 60.);
        assert!(retina.is_intersects(&spanning) && standard.is_intersects(&spanning));
    }

    #[tokio::test]
    #[ignore = "Stage 9: Aqua, Screen Recording and AX; exercises every attached display"]
    async fn native_app_exclusion_rejects_untitled_and_unidentified_windows() {
        let fixture = Fixture::new();
        let initial = desktop().observe(request(None)).await.unwrap();
        eprintln!(
            "Native display coverage {:?}",
            initial
                .monitors
                .iter()
                .map(|m| (&m.id, m.bounds, m.scale_factor))
                .collect::<Vec<_>>()
        );
        assert!(!initial.monitors.is_empty());
        for display in &initial.monitors {
            let window = fixture.launch(&display.id, true, false);
            let native = desktop();
            let frame = focused_frame(&native, &window.id, &window.display).await;
            let ax = coordinator();
            assert_clear_entry(&ax, &window.id).await;
            let binding = native.binding().reference;
            let sample = ax.snapshot(binding, 1, &[], LIMITS).await.unwrap();
            assert_eq!(sample.window.id, window.id);
            assert!(!sample.nodes.is_empty());
            let apps = [BUNDLE_ID.to_uppercase()];
            // Fresh driver policy, with the actual untitled fixture visible.
            let excluded = desktop();
            excluded.configure_exclusions(&apps).unwrap();
            assert_eq!(
                excluded.app_coverage(display.bounds, &apps),
                AppCoverage::Excluded
            );
            assert_eq!(
                excluded.app_coverage(initial.bounds, &apps),
                AppCoverage::Excluded
            );
            assert_eq!(
                excluded.app_coverage(r(display.bounds.x, display.bounds.y, 1, 1), &apps),
                AppCoverage::Uncertain
            );
            for result in [
                excluded.observe(request(Some(&display.id))).await,
                excluded.observe_passive(request(Some(&display.id))).await,
                excluded.observe(request(None)).await,
            ] {
                assert!(
                    matches!(result, Err(DesktopError::Unavailable(reason)) if reason.contains("App exclusion coverage"))
                );
            }
            assert!(matches!(
                ax.snapshot(binding, 1, &apps, LIMITS).await,
                Err(DesktopError::Unavailable(reason)) if reason.contains("Application excluded")
            ));
            for other in initial
                .monitors
                .iter()
                .filter(|other| other.id != display.id)
            {
                // Other unidentified system windows can independently make a
                // source uncertain. Compare with a nonmatching exclusion policy.
                let baseline =
                    desktop().app_coverage(other.bounds, &["com.deskdive.w38.absent".into()]);
                assert_ne!(baseline, AppCoverage::Excluded);
                assert_eq!(excluded.app_coverage(other.bounds, &apps), baseline);
                match baseline {
                    AppCoverage::Covered => {
                        let clear = excluded.observe(request(Some(&other.id))).await.unwrap();
                        assert!(clear.active_window.is_none());
                    }
                    AppCoverage::Uncertain => {
                        assert!(excluded.observe(request(Some(&other.id))).await.is_err())
                    }
                    AppCoverage::Excluded => unreachable!(),
                }
            }
            drop(frame);
            drop(window);
        }
        let window = fixture.launch(&initial.monitors[0].id, false, false);
        let native = desktop();
        let frame = focused_frame(&native, &window.id, &window.display).await;
        let apps = ["com.deskdive.w38.absent".into()];
        assert_eq!(native.app_coverage(frame.bounds, &[]), AppCoverage::Covered);
        native.configure_exclusions(&apps).unwrap();
        assert_eq!(
            native.app_coverage(frame.bounds, &apps),
            AppCoverage::Uncertain
        );
        assert!(matches!(
            native.observe_passive(request(Some(&window.display))).await,
            Err(DesktopError::Unavailable(reason)) if reason.contains("App exclusion coverage")
        ));
        assert!(
            coordinator()
                .snapshot(native.binding().reference, 1, &apps, LIMITS)
                .await
                .is_err()
        );
    }

    // The integration executable supplies just this one AX create-call seam.
    // Ordinary calls go to the real framework. A selected native worker can
    // be parked at the API boundary even if the OS messaging timeout works.
    // This gives reproducible *permanent* hangs, limited to a disposable child
    // process, using the production AX mutexes, Capacity and DesktopBackend.
    static HANG_SNAPSHOT: AtomicBool = AtomicBool::new(false);
    static HANG_ENTRY: AtomicBool = AtomicBool::new(false);
    static SNAPSHOT_HANGS: AtomicUsize = AtomicUsize::new(0);
    static ENTRY_HANGS: AtomicUsize = AtomicUsize::new(0);
    static AX_CALLS: AtomicUsize = AtomicUsize::new(0);

    #[unsafe(export_name = "AXUIElementCreateSystemWide")]
    extern "C" fn fixture_ax_create_system_wide() -> *const c_void {
        AX_CALLS.fetch_add(1, Ordering::SeqCst);
        let current = thread::current();
        let blocked = match current.name() {
            Some("AX SemanticSnapshot") if HANG_SNAPSHOT.load(Ordering::SeqCst) => {
                Some(&SNAPSHOT_HANGS)
            }
            Some("AX SemanticEntry") if HANG_ENTRY.load(Ordering::SeqCst) => Some(&ENTRY_HANGS),
            _ => None,
        };
        if let Some(counter) = blocked {
            counter.fetch_add(1, Ordering::SeqCst);
            loop {
                thread::park();
            }
        }
        type Create = unsafe extern "C" fn() -> *const c_void;
        static CREATE: OnceLock<Create> = OnceLock::new();
        let create = *CREATE.get_or_init(|| unsafe {
            let symbol = libc::dlsym(libc::RTLD_NEXT, c"AXUIElementCreateSystemWide".as_ptr());
            assert!(!symbol.is_null(), "real AX framework entry point");
            assert_ne!(symbol, fixture_ax_create_system_wide as *mut c_void);
            std::mem::transmute::<*mut c_void, Create>(symbol)
        });
        unsafe { create() }
    }

    async fn wait_for_hang(counter: &AtomicUsize) {
        timeout(Duration::from_secs(2), async {
            while counter.load(Ordering::SeqCst) == 0 {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("native AX worker entered the injected permanent hang");
    }

    async fn ax_hang_child(id: &str, display: &str, pid: u32) {
        let desktop = desktop();
        let _cleanup = ReleaseInputs(desktop.clone());
        let frame = focused_frame(&desktop, id, display).await;
        let ax = Arc::new(coordinator());
        assert_clear_entry(&ax, id).await;
        let binding = desktop.binding().reference;
        assert_eq!(
            ax.snapshot(binding, 1, &[], LIMITS)
                .await
                .unwrap()
                .window
                .id,
            id
        );
        assert!(
            AX_CALLS.load(Ordering::SeqCst) > 0,
            "AX test seam must observe actual framework calls"
        );

        // Exercise Apple's actual messaging timeout against a suspended Aqua
        // provider first. The following injected hang also covers an AX call
        // that never returns, regardless of that OS timeout.
        assert_eq!(
            desktop.window_identity(&frame).unwrap().process_id,
            Some(pid)
        );
        let pid = i32::try_from(pid).unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        sleep(Duration::from_millis(50)).await;
        match timeout(Duration::from_secs(1), ax.snapshot(binding, 1, &[], LIMITS))
            .await
            .unwrap()
        {
            Ok(partial) => assert!(
                partial.truncated,
                "suspended AX provider returned a complete snapshot"
            ),
            Err(DesktopError::Unavailable(_)) => {}
            Err(error) => panic!("unexpected AX error from suspended fixture: {error}"),
        }
        assert_eq!(
            timeout(Duration::from_secs(1), desktop.text_entry_evidence())
                .await
                .unwrap()
                .unwrap(),
            TextEntryEvidence::Unavailable
        );
        let calls = AX_CALLS.load(Ordering::SeqCst);
        let visual = timeout(
            Duration::from_secs(3),
            desktop.observe(request(Some(display))),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(visual.active_window.unwrap().id, id);
        assert_eq!(AX_CALLS.load(Ordering::SeqCst), calls);
        assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
        sleep(STATELESS_TIMEOUT * 2).await;
        let ax = Arc::new(coordinator());
        assert_clear_entry(&ax, id).await;

        HANG_SNAPSHOT.store(true, Ordering::SeqCst);
        let stalled = {
            let ax = ax.clone();
            tokio::spawn(async move {
                let started = Instant::now();
                let result = ax.snapshot(binding, 1, &[], LIMITS).await;
                (result, started.elapsed())
            })
        };
        wait_for_hang(&SNAPSHOT_HANGS).await;
        assert_clear_entry(&ax, id).await;
        let (result, elapsed) = timeout(Duration::from_secs(1), stalled)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(DesktopError::Unavailable(reason)) if reason.contains("timed out")
        ));
        eprintln!("Permanent AX snapshot timed out after {elapsed:?}");
        assert!(elapsed <= STATELESS_TIMEOUT + Duration::from_millis(100));
        // New sessions and retries after the backoff still share the occupied
        // native snapshot slot. The blocked thread never receives a resume.
        for _ in 0..3 {
            sleep(STATELESS_TIMEOUT).await;
            assert!(
                timeout(Duration::from_secs(1), ax.snapshot(binding, 1, &[], LIMITS))
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(matches!(
                timeout(
                    Duration::from_secs(1),
                    coordinator().snapshot(binding, 1, &[], LIMITS)
                )
                .await
                .unwrap(),
                Err(DesktopError::Unavailable(reason)) if reason.contains("AX worker busy")
            ));
            assert_eq!(SNAPSHOT_HANGS.load(Ordering::SeqCst), 1);
        }
        assert_clear_entry(&ax, id).await;

        // Keep a real mouse button and a command modifier held while the
        // per-key paste probe occupies the independent ENTRY worker.
        let bounds = frame.active_window.as_ref().unwrap().bounds.unwrap();
        let point = NormPoint::from_pixel(frame.bounds, bounds.x + 20, bounds.y + 60).unwrap();
        desktop
            .apply(
                frame.observation_id,
                Primitive::Move { point },
                Default::default(),
            )
            .await
            .unwrap();
        let trace = Trace::install();
        desktop
            .apply(
                frame.observation_id,
                Primitive::Press {
                    button: MouseButton::Left,
                },
                Default::default(),
            )
            .await
            .unwrap();
        trace.button(Event::LeftMouseDown);
        HANG_ENTRY.store(true, Ordering::SeqCst);
        let active = {
            let desktop = desktop.clone();
            let id = frame.observation_id;
            tokio::spawn(async move {
                desktop
                    .apply(
                        id,
                        Primitive::Key {
                            chord: vec!["Meta".into(), "v".into()],
                        },
                        Default::default(),
                    )
                    .await
            })
        };
        wait_for_hang(&ENTRY_HANGS).await;
        trace.key(
            Event::FlagsChanged,
            KeyCode::COMMAND,
            Flags::CGEventFlagCommand,
        );
        assert!(
            desktop
                .held_inputs()
                .unwrap()
                .unresolved
                .contains(&HeldInput::Key("Meta".into()))
        );
        let t0 = Instant::now();
        desktop.release_all_inputs().await.unwrap();
        trace.key(Event::FlagsChanged, KeyCode::COMMAND, Flags::empty());
        let t2 = trace.button(Event::LeftMouseUp);
        assert_release_bound(
            &desktop,
            &format!("release during permanent AX entry hang, window {id}"),
            t0,
            t2,
        );
        assert!(matches!(
            timeout(Duration::from_secs(1), active)
                .await
                .unwrap()
                .unwrap(),
            Err(DesktopError::Cancelled)
        ));
        for _ in 0..3 {
            sleep(STATELESS_TIMEOUT).await;
            assert_eq!(
                timeout(Duration::from_secs(1), desktop.text_entry_evidence())
                    .await
                    .unwrap()
                    .unwrap(),
                TextEntryEvidence::Unavailable
            );
            assert!(matches!(
                timeout(Duration::from_secs(1), coordinator().focused_entry())
                    .await
                    .unwrap(),
                Err(DesktopError::Unavailable(reason)) if reason.contains("AX worker busy")
            ));
            assert_eq!(ENTRY_HANGS.load(Ordering::SeqCst), 1);
            assert_eq!(SNAPSHOT_HANGS.load(Ordering::SeqCst), 1);
        }
        let before = AX_CALLS.load(Ordering::SeqCst);
        let fresh = timeout(
            Duration::from_secs(3),
            desktop.observe(request(Some(display))),
        )
        .await
        .unwrap()
        .unwrap();
        let passive = timeout(
            Duration::from_secs(3),
            desktop.observe_passive(request(Some(display))),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(fresh.observation_id > frame.observation_id);
        assert_eq!(passive.observation_id, 0);
        assert_eq!(fresh.active_window.unwrap().id, id);
        assert_eq!(
            AX_CALLS.load(Ordering::SeqCst),
            before,
            "capture entered AX while both workers were hung"
        );
    }

    #[test]
    #[ignore = "Stage 9: Aqua, real AX calls and permanently blocked native workers in a child"]
    fn native_ax_permanent_hang_containment() {
        const CHILD: &str = "DESKDIVE_W38_AX_HANG_WINDOW";
        if let Ok(id) = std::env::var(CHILD) {
            let display = std::env::var("DESKDIVE_W38_AX_HANG_DISPLAY").unwrap();
            let pid = std::env::var("DESKDIVE_W38_AX_HANG_PID")
                .unwrap()
                .parse()
                .unwrap();
            let proof = std::env::var_os("DESKDIVE_W38_AX_HANG_PROOF").unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(ax_hang_child(&id, &display, pid));
            fs::write(Path::new(&proof), b"contained").unwrap();
            return;
        }
        let fixture = Fixture::new();
        let window = fixture.primary(false);
        let proof = fixture.dir.path().join("ax-hang-proof");
        let mut child = ChildProcess(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "native_runtime::native_ax_permanent_hang_containment",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, &window.id)
                .env("DESKDIVE_W38_AX_HANG_DISPLAY", &window.display)
                .env(
                    "DESKDIVE_W38_AX_HANG_PID",
                    window.process.0.id().to_string(),
                )
                .env("DESKDIVE_W38_AX_HANG_PROOF", &proof)
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                if !status.success() {
                    release_hang_fixture_edges();
                }
                assert!(status.success(), "AX permanent-hang child failed: {status}");
                break;
            }
            if std::time::Instant::now() >= deadline {
                drop(child);
                release_hang_fixture_edges();
                panic!("AX permanent-hang child missed its deadline");
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            fs::read(&proof).unwrap(),
            b"contained",
            "child must execute the entire proof"
        );
    }

    // If a regression hangs even the test child, the watchdog still clears
    // the two fixture edges after killing it. This is a failed test.
    fn release_hang_fixture_edges() {
        let source = CGEventSource::new(Source::Private).unwrap();
        if unsafe { CGEventSourceKeyState(Source::CombinedSessionState, KeyCode::COMMAND) } {
            let up = CGEvent::new_keyboard_event(source.clone(), KeyCode::COMMAND, false).unwrap();
            up.set_type(Event::FlagsChanged);
            up.set_flags(Flags::empty());
            up.post(Tap::HID);
        }
        if unsafe { CGEventSourceButtonState(Source::CombinedSessionState, Button::Left) } {
            let cursor = CGEvent::new(source.clone()).unwrap().location();
            CGEvent::new_mouse_event(source, Event::LeftMouseUp, cursor, Button::Left)
                .unwrap()
                .post(Tap::HID);
        }
    }

    fn assert_release_bound(desktop: &MacDesktop, sample: &str, t0: Instant, t2: Instant) {
        assert!(desktop.held_inputs().unwrap().clear());
        for code in [
            KeyCode::SHIFT,
            KeyCode::COMMAND,
            KeyCode::LEFT_ARROW,
            KeyCode::RIGHT_ARROW,
        ] {
            assert!(
                !unsafe { CGEventSourceKeyState(Source::CombinedSessionState, code) },
                "key {code} still down"
            );
        }
        assert!(!unsafe { CGEventSourceButtonState(Source::CombinedSessionState, Button::Left) });
        let elapsed = t2
            .checked_duration_since(t0)
            .expect("release must follow the interruption");
        let bound = desktop
            .capabilities()
            .intervention
            .unwrap()
            .relinquishment_bound;
        eprintln!(
            "QuartzEventTap {sample}: t0={t0:?} t2={t2:?} t2-t0={elapsed:?}, bound={bound:?}"
        );
        assert!(elapsed <= bound, "{sample}: {elapsed:?} > {bound:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "Stage 9: physical Escape during held modifier/drag, real Aqua session"]
    async fn native_physical_takeover_measures_last_quartz_release() {
        let fixture = Fixture::new();
        let window = fixture.primary(false);
        for drag in [false, true] {
            let desktop = Arc::new(desktop());
            let _cleanup = ReleaseInputs(desktop.as_ref().clone());
            let frame = focused_frame(&desktop, &window.id, &window.display).await;
            let io = Arc::new(support::Harness::default());
            let control = start_control(
                support::config(),
                desktop.clone(),
                Arc::new(NoopOverlay::default()),
                None,
                ModelBundle {
                    decider: Arc::new(NoopDecider),
                    speech: io.clone(),
                    brain: io.clone(),
                    motor: io.clone(),
                    verify: io.clone(),
                    capabilities: io.capabilities,
                },
            )
            .await
            .unwrap();
            let trace = Trace::install();
            hold_arrows(&desktop, &frame, &trace).await;
            if drag {
                let bounds = frame.active_window.as_ref().unwrap().bounds.unwrap();
                let point = |offset| {
                    NormPoint::from_pixel(frame.bounds, bounds.x + offset, bounds.y + 60).unwrap()
                };
                desktop
                    .apply(
                        frame.observation_id,
                        Primitive::Move { point: point(20) },
                        Default::default(),
                    )
                    .await
                    .unwrap();
                desktop
                    .apply(
                        frame.observation_id,
                        Primitive::Press {
                            button: MouseButton::Left,
                        },
                        Default::default(),
                    )
                    .await
                    .unwrap();
                trace.button(Event::LeftMouseDown);
                desktop
                    .apply(
                        frame.observation_id,
                        Primitive::Move { point: point(80) },
                        Default::default(),
                    )
                    .await
                    .unwrap();
                trace.button(Event::LeftMouseDragged);
                // Drain the remaining sampled drag motion before measuring.
                while let Ok(edge) = trace.received.recv_timeout(Duration::from_millis(100)) {
                    let edge = edge.unwrap();
                    assert!(matches!(edge.kind, Event::LeftMouseDragged) || edge.repeat);
                }
            }
            let status = control.status().await.unwrap();
            let active = {
                let control = control.clone();
                tokio::spawn(async move {
                    control
                        .submit(
                            support::envelope(&status),
                            Update::Ready(Action::Wait(Duration::from_secs(25))),
                        )
                        .await
                })
            };
            timeout(Duration::from_secs(3), async {
                while control.status().await.unwrap().state != SessionState::Running {
                    assert!(!active.is_finished());
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let epoch = control.status().await.unwrap().execution_epoch;
            assert!(!desktop.held_inputs().unwrap().clear());
            eprintln!("Press physical Escape once now (drag={drag}); do not move/click.");
            let press = trace.transition(Duration::from_secs(20));
            assert_eq!(press.source, InputSource::Physical, "{press:?}");
            assert!(
                matches!(press.kind, Event::KeyDown) && press.code == KeyCode::ESCAPE,
                "{press:?}"
            );
            // The same annotated-session tap observes t0 and the last synthetic up.
            // A real Escape release can interleave with the synthetic ups.
            let expected = if drag { 4 } else { 3 };
            let mut releases = Vec::new();
            while releases.len() < expected {
                let edge = trace.transition(Duration::from_secs(2));
                if edge.source == InputSource::Physical
                    && matches!(edge.kind, Event::KeyUp)
                    && edge.code == KeyCode::ESCAPE
                {
                    continue;
                }
                assert_eq!(edge.source, InputSource::Synthetic, "{edge:?}");
                releases.push(edge);
            }
            let mut keys = releases.iter();
            if drag {
                assert!(matches!(keys.next().unwrap().kind, Event::LeftMouseUp));
            }
            let right = keys.next().unwrap();
            let left = keys.next().unwrap();
            let shift = keys.next().unwrap();
            assert!(matches!(right.kind, Event::KeyUp) && right.code == KeyCode::RIGHT_ARROW);
            assert!(matches!(left.kind, Event::KeyUp) && left.code == KeyCode::LEFT_ARROW);
            assert!(matches!(shift.kind, Event::FlagsChanged) && shift.code == KeyCode::SHIFT);
            assert!(!shift.flags.contains(Flags::CGEventFlagShift));
            assert!(
                timeout(Duration::from_secs(2), active)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
            let paused = control.status().await.unwrap();
            assert_eq!(paused.state, SessionState::Paused);
            assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
            assert_ne!(paused.execution_epoch, epoch);
            assert_release_bound(
                &desktop,
                &format!(
                    "{} on window {}",
                    if drag {
                        "held drag/modifier during wait"
                    } else {
                        "held modifier during wait"
                    },
                    window.id
                ),
                press.at,
                shift.at,
            );
            control.stop().await.unwrap();
        }
    }

    #[test]
    #[ignore = "Stage 9: build the stripped release binary with cargo build --locked --release"]
    fn native_stripped_binary_baseline() {
        native_release_profile_preserves_the_stripped_footprint_contract();
        let binary = Path::new(env!("CARGO_BIN_EXE_deskdive"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("release/deskdive");
        let mut file =
            fs::File::open(&binary).expect("build the native release binary before measuring");
        let mut magic = [0; 4];
        file.read_exact(&mut magic).unwrap();
        assert_eq!(magic, [0xcf, 0xfa, 0xed, 0xfe], "native 64-bit Mach-O");
        let bytes = file.metadata().unwrap().len();
        const MIB: u64 = 1024 * 1024;
        const ARM64_V042: u64 = 11_756_616;
        let attribution =
            bytes > 19 * MIB || (cfg!(target_arch = "aarch64") && bytes > ARM64_V042 + 2 * MIB);
        eprintln!(
            "macOS {} stripped DeskDive: {bytes} B ({:.3} MiB); attribution review required={attribution}",
            std::env::consts::ARCH,
            bytes as f64 / MIB as f64
        );
        if cfg!(target_arch = "aarch64") {
            eprintln!(
                "Delta from v0.4.2 M4 baseline: {} B",
                bytes as i64 - ARM64_V042 as i64
            );
        }
        assert!(
            bytes <= 21 * MIB,
            "{bytes} B exceeds the 22,020,096 B release ceiling"
        );
    }
}
