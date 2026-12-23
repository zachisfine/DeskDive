use super::*;
use crate::overlay::layout::appkit_geometry;
use crate::ui_copy::*;
use futures::{FutureExt, StreamExt};

const SCREEN: Rect = Rect {
    x: -320,
    y: 0,
    width: 320,
    height: 480,
};

fn scene(pill: PillState) -> Scene {
    Scene {
        revision: 1,
        bounds: SCREEN,
        shapes: Vec::new(),
        pill,
    }
}

#[derive(Default)]
struct TestSurfaces {
    excluded: bool,
    sharing: bool,
    clean_recording: bool,
    permission_hit: Option<(u64, Rect)>,
    visible: bool,
    editing: bool,
    lost_target: bool,
    inputs: Vec<UiInput>,
    canvas_updates: usize,
    uploads: usize,
    transient: bool,
    dpi: Option<u32>,
    server_time: Option<u32>,
    fail_draw: bool,
    fail_presentation_time: bool,
    fail_visibility: bool,
    confirmed_upload: Option<usize>,
    fail_focus: bool,
    focus_calls: usize,
    stale_on_map: bool,
    fail_remap: bool,
    fail_hide: bool,
    maps: usize,
    full_frames_only: bool,
    pointer: Option<(i32, i32)>,
    damage: Vec<Rect>,
    monitors: Vec<crate::desktop::MonitorInfo>,
    dock: Option<Rect>,
    work_area: Option<Rect>,
    canvas: Option<Pixmap>,
    pill_bounds: Option<Rect>,
    canvas_reset: bool,
}

impl Surfaces for TestSurfaces {
    fn confirm_pill_visible(&mut self) -> ResultOf<()> {
        if !self.visible || std::mem::take(&mut self.fail_visibility) {
            return Err(OverlayError::Unavailable("Pill not visible".into()));
        }
        self.confirmed_upload = Some(self.uploads);
        Ok(())
    }

    fn clean_recording(&self) -> bool {
        self.clean_recording
    }
    fn permission_scroll_hit(&mut self, hit: (u64, Rect)) {
        self.permission_hit = Some(hit);
    }
    fn take_canvas_reset(&mut self) -> bool {
        std::mem::take(&mut self.canvas_reset)
    }
    fn presentation_time(&mut self) -> ResultOf<Option<u32>> {
        if std::mem::take(&mut self.fail_presentation_time) {
            return Err(OverlayError::Backend("presentation time".into()));
        }
        Ok(self.server_time)
    }
    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
        if !self.monitors.is_empty() {
            return Ok(self.monitors.clone());
        }
        Ok(vec![crate::desktop::MonitorInfo {
            id: "test".into(),
            bounds: self.dock.unwrap_or(SCREEN),
            scale_factor: self.dpi.unwrap_or(96) as f64 / 96.0,
            primary: true,
            work_area: self.work_area,
        }])
    }
    fn supports_partial_canvas_updates(&self) -> bool {
        !self.full_frames_only
    }
    fn supports_transient_canvas(&self) -> bool {
        self.transient
    }
    fn pointer_position(&self) -> ResultOf<Option<(i32, i32)>> {
        Ok(self.pointer)
    }
    fn draw_with_annotations(
        &mut self,
        update: DrawUpdate<'_>,
        passive: Option<&Pixmap>,
    ) -> ResultOf<()> {
        self.draw_update(update)?;
        self.sharing = passive.is_some_and(has_marks);
        Ok(())
    }
    fn draw_update(&mut self, update: DrawUpdate<'_>) -> ResultOf<()> {
        if std::mem::take(&mut self.fail_draw) {
            return Err(OverlayError::Backend("one-shot draw error".into()));
        }
        self.uploads += 1;
        self.damage = update.damage.unwrap_or_default().to_vec();
        self.draw(
            update.canvas,
            update.pill,
            update.workspace,
            update.pill_bounds,
        )
    }
    fn capture_excluded(&self) -> ResultOf<bool> {
        Ok(self.excluded)
    }
    fn workspace(&self) -> ResultOf<Rect> {
        Ok(SCREEN)
    }
    fn draw(&mut self, canvas: Option<&Pixmap>, pill: &Pixmap, _: Rect, b: Rect) -> ResultOf<()> {
        assert_eq!((pill.width(), pill.height()), (b.width, b.height));
        self.pill_bounds = Some(b);
        if let Some(canvas) = canvas {
            self.canvas_updates += 1;
            self.canvas = Some(canvas.clone());
        }
        Ok(())
    }
    fn set_visible(&mut self, visible: bool) -> ResultOf<()> {
        if visible && std::mem::take(&mut self.fail_remap) {
            return Err(OverlayError::Backend("one-shot remap error".into()));
        }
        if !visible && std::mem::take(&mut self.fail_hide) {
            self.visible = false; // Pill was unmapped before the Canvas failed.
            return Err(OverlayError::Backend("canvas unmap".into()));
        }
        if visible {
            self.maps += 1;
            self.stale_on_map = self.canvas.as_ref().is_some_and(has_marks);
        }
        self.visible = visible;
        Ok(())
    }
    fn set_editing(&mut self, editing: bool) -> ResultOf<()> {
        assert!(!editing || self.visible);
        if editing {
            self.focus_calls += 1;
            if std::mem::take(&mut self.fail_focus) {
                return Err(OverlayError::Backend("focus".into()));
            }
        }
        if !editing && self.lost_target {
            return Err(OverlayError::Backend("BadWindow".into()));
        }
        self.editing = editing;
        Ok(())
    }
    fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
        Ok(std::mem::take(&mut self.inputs))
    }
}

fn center(b: Rect) -> (i32, i32) {
    (b.x + b.width as i32 / 2, b.y + b.height as i32 / 2)
}

// A quiet Canvas may still own the noninteractive black shadow.
fn has_marks(p: &Pixmap) -> bool {
    p.pixels().iter().any(|pixel| {
        pixel.red() != 0 || pixel.green() != 0 || pixel.blue() != 0 || pixel.alpha() > 56
    })
}

fn click(region: Option<Rect>) -> UiInput {
    let (x, y) = center(region.unwrap());
    UiInput::Click(x, y, InputSource::Physical, Instant::now())
}

#[test]
fn appkit_delayed_event_uses_its_capture_time_and_never_projects_into_the_future() {
    let now = Instant::now();
    assert_eq!(
        appkit_event_instant(now, 600.75, 600.125),
        now - Duration::from_millis(625)
    );
    assert_eq!(appkit_event_instant(now, 600.75, 601.0), now);
}

#[test]
fn appkit_click_needs_a_native_event_without_a_generator_or_our_marker() {
    let marker = 123;
    assert!(appkit_physical_click(Some((0, 0)), marker));
    assert!(!appkit_physical_click(None, marker));
    assert!(!appkit_physical_click(Some((0, marker)), marker));
    assert!(!appkit_physical_click(Some((55, 0)), marker));
}

#[test]
fn narrow_pill_preserves_status_and_review_controls() {
    for (state, status) in [
        (PillState::Ready, STATUS_READY),
        (PillState::Listening, STATUS_LISTENING),
        (PillState::Running, STATUS_RUNNING),
        (PillState::Editing, STATUS_EDITING),
        (PillState::Paused, STATUS_PAUSED),
        (
            PillState::Reviewing(ReviewPrompt {
                review_id: 1,
                presentation_id: 101,
                details: ReviewDetails::from_summary(""),
                deadline: Instant::now(),
            }),
            STATUS_REVIEWING,
        ),
        (PillState::Terminated, STATUS_TERMINATED),
    ] {
        assert_eq!(state.status(), status);
        let s = scene(state);
        let layout = PillLayout::new(&s, SCREEN);
        assert!(layout.bounds.x >= SCREEN.x && layout.bounds.x + layout.bounds.width as i32 <= 0);
        for item in [
            layout.stop,
            layout.confirm,
            layout.cancel,
            layout.resume,
            layout.editor,
        ]
        .into_iter()
        .flatten()
        {
            assert!(item.x >= 0 && item.x + item.width as i32 <= layout.bounds.width as i32);
            assert!(item.y >= 0 && item.y as u32 + item.height <= layout.bounds.height);
            if s.pill != PillState::Editing {
                assert!(layout::intersection(item, layout.status).is_none());
            }
        }
    }
}

#[test]
fn focus_requires_ack_and_unfocused_keystrokes_are_ignored() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running), true).unwrap();
    let edit = click(hud.layout.as_ref().unwrap().editor);
    hud.windows.inputs = vec![edit, UiInput::Text("x".into())];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::BeginEdit
    );
    assert!(!hud.windows.editing && hud.command.is_empty());
    hud.present(scene(PillState::Editing), true).unwrap();
    assert!(hud.windows.editing);
    hud.windows.inputs = vec![
        UiInput::Text("界a".into()),
        UiInput::Backspace,
        UiInput::Enter,
    ];
    hud.poll().unwrap();
    assert!(!hud.windows.editing);
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::SubmitCommand("界".into())
    );
    assert_eq!(
        hud.windows.canvas_updates,
        if cfg!(target_os = "macos") { 1 } else { 2 }
    );
}

#[test]
fn leaving_the_editor_notifies_control_without_submitting_a_draft() {
    for exit in [UiInput::FocusLost, UiInput::Escape] {
        let mut hud = Hud::new(TestSurfaces::default(), Events::default());
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing), true).unwrap();
        hud.windows.inputs = vec![UiInput::Text("draft".into()), exit, UiInput::Enter];
        hud.poll().unwrap();
        assert!(!hud.windows.editing);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::CancelEdit
        );
        assert!(events.next().now_or_never().is_none());
    }
}

#[test]
fn capture_barrier_defers_mapping_until_the_outermost_restore() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    hud.request(Command::Hide).unwrap();
    hud.request(Command::Hide).unwrap();
    hud.present(scene(PillState::Editing), true).unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && hud.windows.editing);
    hud.request(Command::Hide).unwrap();
    assert!(!hud.windows.visible && !hud.windows.editing);
    hud.present(scene(PillState::Running), true).unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && !hud.windows.editing);
}

#[test]
fn native_capture_exclusion_keeps_stop_live() {
    let mut hud = Hud::new(
        TestSurfaces {
            excluded: true,
            ..Default::default()
        },
        Events::default(),
    );
    let mut events = hud.events.stream();
    hud.present(scene(PillState::Running), true).unwrap();
    hud.request(Command::Hide).unwrap();
    assert!(hud.windows.visible);
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().stop));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible);
}

#[test]
fn stop_survives_a_capture_race_or_a_destroyed_focus_target() {
    for lost_target in [true, false] {
        let mut hud = Hud::new(
            TestSurfaces {
                lost_target,
                ..Default::default()
            },
            Events::default(),
        );
        let mut events = hud.events.stream();
        hud.present(scene(PillState::Editing), true).unwrap();
        hud.windows
            .inputs
            .push(click(hud.layout.as_ref().unwrap().stop));
        if !lost_target {
            hud.request(Command::Hide).unwrap();
        }
        assert_eq!(hud.poll().is_err(), lost_target);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::StopClicked
        );
    }
}

#[test]
fn scene_origin_is_independent_of_workspace_origin() {
    let mut s = scene(PillState::Ready);
    s.bounds = Rect {
        x: -200,
        y: 100,
        width: 100,
        height: 50,
    };
    s.shapes = vec![OverlayShape::Circle {
        center: NormPoint { x: 0.0, y: 0.0 },
        radius_px: 15.0,
    }];
    let mut renderer = Renderer::new();
    let image = renderer
        .render(
            &s,
            SCREEN,
            SCREEN,
            &HudPresentation::None,
            DEFAULT_TOP_OFFSET,
        )
        .unwrap();
    assert!(image.canvas.pixel(135, 100).unwrap().alpha() > 0);
    assert_eq!(image.canvas.pixel(15, 0).unwrap().alpha(), 0);
    s.shapes.push(OverlayShape::Arrow {
        from: NormPoint { x: -1.0, y: 0.0 },
        to: NormPoint { x: 0.0, y: 0.0 },
    });
    assert!(
        renderer
            .render(
                &s,
                SCREEN,
                SCREEN,
                &HudPresentation::None,
                DEFAULT_TOP_OFFSET
            )
            .is_err()
    );
}

#[test]
fn safe_area_inset_shifts_only_the_pill_while_preserving_top_offset_and_canvas() {
    let mut s = scene(PillState::Running);
    let start = NormPoint { x: 0., y: 0. };
    let end = NormPoint { x: 1., y: 1. };
    s.shapes = vec![
        OverlayShape::Circle {
            center: start,
            radius_px: 15.,
        },
        OverlayShape::Box {
            bounds: Rect {
                x: -260,
                y: 22,
                width: 80,
                height: 30,
            },
        },
        OverlayShape::Arrow {
            from: start,
            to: end,
        },
        OverlayShape::Label {
            at: end,
            text: "Corner".into(),
        },
    ];
    let dock = Rect {
        x: -280,
        width: 280,
        height: 360,
        ..SCREEN
    };
    let reference = Renderer::new()
        .render(&s, SCREEN, dock, &HudPresentation::None, DEFAULT_TOP_OFFSET)
        .unwrap();

    let work_area = Some(Rect {
        y: dock.y + 76,
        height: dock.height - 76,
        ..dock
    });
    let mut default_hud = Hud::new(
        TestSurfaces {
            dock: Some(dock),
            work_area,
            ..Default::default()
        },
        Events::default(),
    );
    default_hud.present(s.clone(), true).unwrap();
    let shifted = default_hud.windows.pill_bounds.unwrap();
    assert_eq!(
        shifted.x,
        dock.x + ((dock.width - shifted.width) / 2) as i32
    );
    assert_eq!(shifted.y, dock.y + DEFAULT_TOP_OFFSET as i32 + 76);

    let mut zero_gap_hud = Hud::with_top_offset(
        TestSurfaces {
            dock: Some(dock),
            work_area,
            ..Default::default()
        },
        Events::default(),
        0,
    );
    zero_gap_hud.present(s.clone(), true).unwrap();
    let pill = zero_gap_hud.windows.pill_bounds.unwrap();
    assert_eq!((pill.x, pill.width), (shifted.x, shifted.width));
    assert_eq!(pill.y, dock.y + 76);
    assert!(pill.y + pill.height as i32 <= dock.y + dock.height as i32);
    assert_eq!(zero_gap_hud.workspace, SCREEN);
    let canvas = zero_gap_hud.windows.canvas.as_ref().unwrap();
    assert_eq!(
        (canvas.width(), canvas.height()),
        (SCREEN.width, SCREEN.height)
    );
    assert!(canvas.pixel(15, 0).unwrap().alpha() > 0);
    assert!(
        canvas
            .pixels()
            .iter()
            .zip(reference.canvas.pixels())
            .all(|(a, b)| a == b || (b.alpha() == 0 && a.alpha() <= 56))
    );

    s.pill = PillState::Editing;
    zero_gap_hud.present(s, true).unwrap();
    assert_eq!(zero_gap_hud.windows.pill_bounds.unwrap().width, dock.width);
    zero_gap_hud.windows.work_area = Some(Rect {
        y: dock.y + (dock.height - pill.height) as i32,
        height: pill.height,
        ..dock
    });
    zero_gap_hud.windows.inputs.push(UiInput::Redraw);
    zero_gap_hud.poll().unwrap();
    let clamped = zero_gap_hud.windows.pill_bounds.unwrap();
    assert_eq!(
        clamped.y + clamped.height as i32,
        dock.y + dock.height as i32
    );
    assert_eq!(
        zero_gap_hud.windows.canvas_updates,
        if cfg!(target_os = "macos") { 2 } else { 3 }
    );
}

#[test]
fn appkit_top_inset_handles_retina_notch_and_non_notched_displays() {
    use appkit_geometry::top_inset;
    // AppKit measures upward. A Dock at the bottom must not count toward the top.
    assert_eq!(top_inset((480., 400.), (530., 312.), 32., 2.), 76);
    assert_eq!(top_inset((-400., 400.), (-400., 400.), 38., 2.), 76);
    assert_eq!(top_inset((0., 900.), (40., 836.), 0., 1.), 24);
    assert_eq!(top_inset((0., 900.), (0., 910.), -4., 2.), 0);
}

#[test]
fn appkit_clicks_stay_local_to_the_shifted_pill() {
    use appkit_geometry::{flip_y, local_pixel};
    let now = Instant::now();
    let review = PillState::Reviewing(ReviewPrompt {
        review_id: 7,
        presentation_id: 107,
        details: ReviewDetails::from_summary(""),
        deadline: now + Duration::from_secs(5),
    });
    for state in [PillState::Running, review] {
        let s = scene(state);
        let layout = PillLayout::with_top_offset(&s, SCREEN, 94);
        for scale in [1., 2.] {
            let height = f64::from(layout.bounds.height) / scale;
            let top = f64::from(layout.bounds.y) / scale - 400.;
            let bottom = flip_y(900., top, height);
            assert_eq!(bottom + height, 900. - top);
            for (region, expected) in [
                (layout.stop, OverlayEvent::StopClicked),
                (layout.editor, OverlayEvent::BeginEdit),
                (layout.confirm, confirmation(7, 107)),
                (layout.cancel, OverlayEvent::CancelClicked(7)),
            ] {
                let Some(r) = region else { continue };
                let x = (f64::from(r.x) + 0.5) / scale;
                let y = (f64::from(r.y) + 0.5) / scale;
                let (px, py) = local_pixel(x, 900. - top - y - bottom, height, scale);
                assert_eq!((px, py), (r.x, r.y));
                assert_eq!(
                    layout.hit_test(&s.pill, px, py, now, InputSource::Physical),
                    Some(expected)
                );
            }
        }
    }
}

fn live_hud() -> Hud<TestSurfaces> {
    Hud::new(
        TestSurfaces {
            transient: true,
            ..Default::default()
        },
        Events::default(),
    )
}

// Drive the same request channel as the worker, pausing at dequeue and at
// acknowledgement without relying on a scheduler race.
fn queued_hud() -> (NativeOverlay, Hud<TestSurfaces>, mpsc::Receiver<Request>) {
    let (tx, rx) = mpsc::channel();
    let hud = live_hud();
    let overlay = NativeOverlay {
        requests: Some(Arc::new(tx)),
        shared: hud.shared.clone(),
        events: hud.events.clone(),
        waker: None,
        supports_confirmation: true,
        worker: None,
    };
    (overlay, hud, rx)
}

fn exclusive_request(overlay: &NativeOverlay, dry_run: bool) -> BoxFuture<'_, ResultOf<()>> {
    let scene = scene(PillState::Running);
    if dry_run {
        overlay.present_dry_run(
            scene,
            HudContext::default(),
            vec![ConfirmPreview::drag((-40, 50), (-20, 80))],
        )
    } else {
        let PillState::Reviewing(prompt) = review_state() else {
            unreachable!()
        };
        overlay.present_trusted(
            scene,
            HudContext::default(),
            TrustedPresentation::DesktopReview {
                prompt,
                preview: None,
            },
        )
    }
}

#[tokio::test]
async fn dropped_queued_presentation_cannot_draw_over_a_new_reservation() {
    for dry_run in [false, true] {
        let (overlay, mut hud, rx) = queued_hud();
        let mut first = exclusive_request(&overlay, dry_run);
        assert!(first.as_mut().now_or_never().is_none());
        drop(first);
        let mut second = exclusive_request(&overlay, !dry_run);
        assert!(second.as_mut().now_or_never().is_none());
        let (stale, ack) = rx.try_recv().unwrap();
        ack(hud.request(stale));
        assert_eq!(
            hud.windows.uploads, 0,
            "cancelled ticket reached the display"
        );
        assert!(hud.scene.is_none());
        let (current, ack) = rx.try_recv().unwrap();
        ack(hud.request(current));
        second.await.unwrap();
        assert_eq!(hud.windows.uploads, 1);
        assert_eq!(overlay.active_trusted().is_some(), dry_run);
    }
}

#[tokio::test]
async fn failed_exclusive_presentation_cannot_reappear_on_poll() {
    for dry_run in [false, true] {
        for stage in ["paint", "map", "acknowledge"] {
            let (overlay, mut hud, rx) = queued_hud();
            hud.windows.fail_draw = stage == "paint";
            hud.windows.fail_remap = stage == "map";
            hud.windows.fail_presentation_time = stage == "acknowledge";
            let mut first = exclusive_request(&overlay, dry_run);
            assert!(first.as_mut().now_or_never().is_none());
            let (command, ack) = rx.try_recv().unwrap();
            ack(hud.request(command));
            assert!(first.await.is_err());

            let uploads = hud.windows.uploads;
            hud.poll().unwrap();
            hud.windows.inputs.push(UiInput::Redraw);
            hud.poll().unwrap();
            assert_eq!(hud.windows.uploads, uploads, "{stage}, dry_run={dry_run}");
            assert!(!hud.windows.visible);
            assert!(overlay.active_trusted().is_none());

            let mut replacement = exclusive_request(&overlay, !dry_run);
            assert!(replacement.as_mut().now_or_never().is_none());
            let (command, ack) = rx.try_recv().unwrap();
            ack(hud.request(command));
            replacement.await.unwrap();
            assert!(hud.windows.visible);
            assert_eq!(overlay.active_trusted().is_some(), dry_run);
        }
    }
}

#[tokio::test]
async fn late_draw_error_cannot_release_a_retried_presentation() {
    let (overlay, mut hud, rx) = queued_hud();
    hud.windows.fail_draw = true;
    let mut first = exclusive_request(&overlay, false);
    assert!(first.as_mut().now_or_never().is_none());
    let (command, ack) = rx.try_recv().unwrap();
    let failed = hud.request(command);
    assert!(failed.is_err());

    // Retry with the very same review ID before observing the first error.
    let mut retry = exclusive_request(&overlay, false);
    assert!(retry.as_mut().now_or_never().is_none());
    ack(failed);
    assert!(first.await.is_err());
    assert!(matches!(
        exclusive_request(&overlay, true).now_or_never(),
        Some(Err(_))
    ));
    let (command, ack) = rx.try_recv().unwrap();
    ack(hud.request(command));
    retry.await.unwrap();
    assert_eq!(hud.windows.uploads, 1);
    assert!(overlay.active_trusted().is_some());
}

#[tokio::test]
async fn a_dropped_committed_preview_can_be_replaced_before_its_ack() {
    let (overlay, mut hud, rx) = queued_hud();
    let mut first = exclusive_request(&overlay, true);
    assert!(first.as_mut().now_or_never().is_none());
    let (command, first_ack) = rx.try_recv().unwrap();
    hud.request(command).unwrap();
    assert_eq!(hud.windows.uploads, 1);
    drop(first);

    let mut next = exclusive_request(&overlay, true);
    assert!(next.as_mut().now_or_never().is_none());
    let (command, next_ack) = rx.try_recv().unwrap();
    hud.request(command).unwrap();
    first_ack(Ok(()));
    // A late acknowledgement cannot dismiss the replacement.
    assert!(matches!(
        exclusive_request(&overlay, false).now_or_never(),
        Some(Err(_))
    ));
    next_ack(Ok(()));
    next.await.unwrap();
    assert_eq!(hud.windows.uploads, 2);
}

#[tokio::test]
async fn dropped_committed_presentation_stays_claimed_until_dismissal() {
    let (overlay, mut hud, rx) = queued_hud();
    let mut first = exclusive_request(&overlay, false);
    assert!(first.as_mut().now_or_never().is_none());
    let (command, ack) = rx.try_recv().unwrap();
    hud.request(command).unwrap();
    assert_eq!(hud.windows.uploads, 1);
    drop(first);
    assert!(overlay.active_trusted().is_some());
    ack(Ok(()));
    for competing in [true, false] {
        assert!(matches!(
            exclusive_request(&overlay, competing).now_or_never(),
            Some(Err(_))
        ));
    }
    assert!(rx.try_recv().is_err());
    let mut dismiss = overlay.present(scene(PillState::Ready));
    assert!(dismiss.as_mut().now_or_never().is_none());
    let (command, ack) = rx.try_recv().unwrap();
    ack(hud.request(command));
    dismiss.await.unwrap();
    let mut next = exclusive_request(&overlay, true);
    assert!(next.as_mut().now_or_never().is_none());
    let (command, ack) = rx.try_recv().unwrap();
    ack(hud.request(command));
    next.await.unwrap();
}

fn show(hud: &mut Hud<TestSurfaces>, state: PillState) {
    hud.request(Command::Present(
        scene(state),
        Some(HudContext {
            generation_id: 7,
            command: Some("open calendar".into()),
            ..Default::default()
        }),
    ))
    .unwrap();
}

fn feedback(hud: &Hud<TestSurfaces>, generation_id: u64, seq: u64, kind: HudCueKind) {
    hud.shared.feedback.lock().unwrap().push(HudCue {
        generation_id,
        seq,
        at: Instant::now(),
        kind,
    });
}

#[tokio::test(start_paused = true)]
async fn running_and_listening_do_not_wake_to_breathe() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Ready);
    tokio::time::advance(Duration::from_secs(1)).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.uploads, 1);
    for state in [PillState::Running, PillState::Listening] {
        show(&mut hud, state);
        let start = hud.windows.uploads;
        for _ in 0..125 {
            tokio::time::advance(Duration::from_millis(8)).await;
            hud.poll().unwrap();
        }
        assert_eq!(hud.windows.uploads - start, 0);
        hud.request(Command::Hide).unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        hud.poll().unwrap();
        assert_eq!(hud.windows.uploads - start, 0);
        hud.request(Command::Restore).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn pointer_motion_does_not_paint_a_cursor_and_ripple_restores_the_guide() {
    let mut hud = live_hud();
    let mut s = scene(PillState::Running);
    s.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -251,
            y: 150,
            width: 70,
            height: 100,
        },
    });
    hud.request(Command::Present(s, Some(HudContext::default())))
        .unwrap();
    let base = hud.windows.canvas.clone().unwrap();
    hud.windows.pointer = Some((-265, 200));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.windows.canvas.as_ref().unwrap().data() == base.data());
    let count = hud.windows.canvas_updates;
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, count);
    hud.windows.pointer = Some((-40, 350));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, count);
    hud.windows.pointer = None;
    feedback(&hud, 0, 1, HudCueKind::Click { at: (-265, 200) });
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    tokio::time::advance(Duration::from_millis(320)).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas.as_ref().unwrap().data(), base.data());
}

#[tokio::test(start_paused = true)]
async fn feedback_rejects_old_generations_and_sequences_and_cannot_edit_a_draft() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Listening);
    for (generation, seq, text) in [
        (7, 2, "valid"),
        (7, 1, "old"),
        (7, 2, "duplicate"),
        (6, 99, "stale"),
    ] {
        feedback(&hud, generation, seq, HudCueKind::Partial(text.into()));
    }
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.animation.partial, "valid");
    show(&mut hud, PillState::Editing);
    hud.windows.inputs.push(UiInput::Text("draft".into()));
    feedback(&hud, 7, 3, HudCueKind::Partial("ignored".into()));
    hud.poll().unwrap();
    assert_eq!(hud.command, "draft");
    show(&mut hud, PillState::Running);
    assert!(hud.command.is_empty() && hud.animation.partial.is_empty());
    let expected = hud
        .renderer
        .pill(
            &PillState::Running,
            hud.layout.as_ref().unwrap(),
            "open calendar",
            None,
        )
        .unwrap();
    assert_eq!(hud.pill.as_ref().unwrap().data(), expected.data());
    assert_eq!(hud.scene.as_ref().unwrap().revision, 1);
}

#[tokio::test(start_paused = true)]
async fn paused_and_terminated_clear_all_action_marks() {
    let mut hud = live_hud();
    for (n, state) in [PillState::Paused, PillState::Terminated]
        .into_iter()
        .enumerate()
    {
        show(&mut hud, PillState::Running);
        feedback(&hud, 7, n as u64, HudCueKind::Shortcut("Ctrl+A".into()));
        tokio::time::advance(FRAME).await;
        hud.poll().unwrap();
        assert!(has_marks(hud.windows.canvas.as_ref().unwrap()));
        show(&mut hud, state);
        assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
        assert!(!hud.animation.active());
    }
}

#[tokio::test(start_paused = true)]
async fn cursor_does_not_reupload_a_stationary_target_and_completed_marks_expire() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    let target = HudTarget {
        point: (-140, 220),
        bounds: Some(Rect {
            x: -300,
            y: 150,
            width: 260,
            height: 230,
        }),
    };
    feedback(&hud, 7, 1, HudCueKind::Target(target));
    feedback(&hud, 7, 2, HudCueKind::Shortcut("F5".into()));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    let locked = hud.windows.canvas.clone().unwrap();
    let uploads = hud.windows.canvas_updates;
    for pointer in [Some(target.point), Some((-1, 0)), None] {
        hud.windows.pointer = pointer;
        tokio::time::advance(FRAME).await;
        hud.poll().unwrap();
        assert_eq!(hud.windows.canvas_updates, uploads);
    }
    assert_eq!(hud.windows.canvas.as_ref().unwrap().data(), locked.data());
    feedback(&hud, 7, 3, HudCueKind::ActionFinished);
    tokio::time::advance(Duration::from_millis(220)).await;
    hud.poll().unwrap();
    let faded = hud.windows.canvas.as_ref().unwrap();
    assert_eq!(faded.pixel(180, 220).unwrap().alpha(), 0);
    assert!(faded.data().iter().any(|v| *v != 0));
    tokio::time::advance(Duration::from_millis(880)).await;
    hud.poll().unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[test]
fn explicit_review_reticle_is_static_even_without_compositing() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let review = scene(PillState::Reviewing(ReviewPrompt {
        review_id: 3,
        presentation_id: 103,
        details: ReviewDetails::from_summary("Confirm"),
        deadline: Instant::now() + Duration::from_secs(10),
    }));
    let context = HudContext {
        presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            prompt: match &review.pill {
                PillState::Reviewing(prompt) => prompt.clone(),
                _ => unreachable!(),
            },
            preview: Some(ConfirmPreview::target(HudTarget {
                point: (-130, 231),
                bounds: None,
            })),
        }),
        ..Default::default()
    };
    hud.request(Command::Present(review, Some(context)))
        .unwrap();
    let canvas = hud.windows.canvas.as_ref().unwrap();
    assert_eq!(canvas.pixel(190, 231).unwrap().alpha(), 0);
    assert!(canvas.pixel(207, 244).unwrap().alpha() > 0);
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, 1);
    show(&mut hud, PillState::Paused);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

fn confirmation(review_id: u64, presentation_id: u64) -> OverlayEvent {
    OverlayEvent::ConfirmClicked(ReviewActivation {
        review_id,
        presentation_id,
        verified_origin: true,
    })
}

fn review_state() -> PillState {
    PillState::Reviewing(ReviewPrompt {
        review_id: 32,
        presentation_id: 132,
        details: ReviewDetails::from_summary("Send"),
        deadline: Instant::now() + Duration::from_secs(30),
    })
}

#[test]
fn audit_queued_stop_precedes_dpi_redraw() {
    let mut hud = live_hud();
    let mut events = hud.events.stream();
    hud.windows.dock = Some(Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    });
    hud.windows.dpi = Some(96);
    show(&mut hud, review_state());
    let stop = click(hud.layout.as_ref().unwrap().stop);
    hud.windows.dpi = Some(144);
    // The original Stop remains effective after the next layout moves it away.
    let UiInput::Click(x, y, _, _) = stop else {
        unreachable!()
    };
    let next = hud.layout(&scene(review_state()), SCREEN).unwrap();
    assert_eq!(
        next.hit_test(&review_state(), x, y, Instant::now(), InputSource::Physical),
        None
    );
    hud.windows.inputs = vec![UiInput::Redraw, stop];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    assert_eq!(hud.layout.as_ref().unwrap().scale, 1.5);
}

#[test]
fn audit_live_stop_is_fixed_in_display_pixels() {
    let mut hud = live_hud();
    for width in [1920, 320, 220] {
        hud.windows.dock = Some(Rect {
            x: -2048,
            y: 117,
            width,
            height: 1080,
        });
        for scale in [1., 1.5, 2., 0.5, 3.] {
            hud.options.scale = Some(scale);
            let mut reference = None;
            for state in [
                PillState::Ready,
                PillState::Listening,
                PillState::Running,
                PillState::Paused,
            ] {
                show(&mut hud, state);
                let l = hud.layout.as_ref().unwrap();
                let host = hud.windows.dock.unwrap();
                let left = l.bounds.x - host.x;
                let right = (host.x + host.width as i32) - (l.bounds.x + l.bounds.width as i32);
                assert!((left - right).abs() <= 1);
                let mut stop = l.stop.unwrap();
                assert!(stop.width + 1 >= (68. * l.scale).round() as u32);
                assert!(stop.height.abs_diff((32. * l.scale).round() as u32) <= 1);
                stop.x += l.bounds.x;
                stop.y += l.bounds.y;
                assert_eq!(*reference.get_or_insert(stop), stop);
            }
        }
    }
}

#[test]
fn audit_restore_retries_a_deferred_draw_failure() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    hud.request(Command::Hide).unwrap();
    show(&mut hud, PillState::Editing);
    hud.windows.fail_draw = true;
    assert!(hud.request(Command::Restore).is_err());
    assert!(!hud.windows.visible && hud.pending_remap && hud.deferred);
    let uploads = hud.windows.uploads;
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && hud.windows.editing && !hud.deferred);
    assert_eq!(hud.hidden, 0);
    assert_eq!(hud.windows.uploads, uploads + 1);
}

#[tokio::test(start_paused = true)]
async fn audit_plain_present_is_static_and_discards_live_impacts() {
    let mut hud = live_hud();
    hud.windows.pointer = Some((-124, 220));
    hud.request(Command::Present(scene(PillState::Running), None))
        .unwrap();
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.uploads, 1);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn audit_interrupt_discards_pending_and_rendered_impacts() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Click { at: (-100, 230) });
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.animation.active());
    feedback(&hud, 7, 2, HudCueKind::Shortcut("Ctrl+A".into()));
    hud.request(Command::Present(
        scene(PillState::Listening),
        Some(HudContext {
            generation_id: 8,
            ..Default::default()
        }),
    ))
    .unwrap();
    assert!(!hud.animation.active());
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn audit_target_expires_without_finish() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(
        &hud,
        7,
        1,
        HudCueKind::Target(HudTarget {
            point: (-140, 200),
            bounds: None,
        }),
    );
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.animation.active());
    tokio::time::advance(Duration::from_secs(3)).await;
    hud.poll().unwrap();
    assert!(!hud.animation.active());
}

#[tokio::test(start_paused = true)]
async fn full_frame_surfaces_show_one_finite_ripple_without_following_pointer() {
    let mut hud = live_hud();
    hud.windows.full_frames_only = true;
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Click { at: (-140, 200) });
    for i in 0..7 {
        hud.windows.pointer = Some((-20 - i, 210));
        tokio::time::advance(FRAME).await;
        hud.poll().unwrap();
    }
    assert_eq!(hud.windows.uploads, 8);
    assert_eq!(hud.windows.canvas_updates, 8);
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, 9);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert_eq!(hud.windows.canvas_updates, 9);
}

#[test]
fn feedback_returns_while_the_real_inbox_is_locked() {
    let overlay =
        NativeOverlay::start(|| Ok(TestSurfaces::default()), HudOptions::default()).unwrap();
    let cue = HudCue {
        generation_id: 0,
        seq: 1,
        at: Instant::now(),
        kind: HudCueKind::Partial("busy".into()),
    };
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let mut guard = overlay.shared.feedback.lock().unwrap();
        scope.spawn(|| {
            overlay.feedback(cue.clone());
            tx.send(()).unwrap();
        });
        let returned = rx.recv_timeout(Duration::from_secs(2));
        assert!(guard.drain(0).is_empty());
        drop(guard);
        returned.expect("feedback blocked waiting for the inbox");
    });
    overlay.feedback(cue);
    assert_eq!(overlay.shared.feedback.lock().unwrap().drain(0).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn finished_instant_shortcut_survives_only_until_its_original_deadline() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Shortcut("Ctrl+A".into()));
    hud.request(Command::Finish(
        scene(PillState::Ready),
        HudContext {
            generation_id: 8,
            ..Default::default()
        },
    ))
    .unwrap();
    assert!(hud.animation.active());
    feedback(&hud, 7, 2, HudCueKind::Click { at: (-100, 100) });
    tokio::time::advance(Duration::from_millis(1100)).await;
    hud.poll().unwrap();
    assert!(!hud.animation.active());
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[test]
fn physical_annotation_targets_stay_fixed_as_labels_scale() {
    let mut hud = live_hud();
    let mut s = scene(PillState::Ready);
    let start = NormPoint { x: 0.25, y: 0.25 };
    let end = NormPoint { x: 0.75, y: 0.75 };
    s.shapes = vec![
        OverlayShape::Circle {
            center: start,
            radius_px: 32.,
        },
        OverlayShape::Box {
            bounds: Rect {
                x: -300,
                y: 230,
                width: 34,
                height: 80,
            },
        },
        OverlayShape::Arrow {
            from: start,
            to: end,
        },
        OverlayShape::Label {
            at: end,
            text: "Result".into(),
        },
    ];
    let mut label_sizes = std::collections::HashSet::new();
    for scale in [1., 0.5, 1.5, 2., 3.] {
        hud.options.scale = Some(scale);
        hud.windows.dock = Some(Rect {
            width: 3840,
            height: 2160,
            ..SCREEN
        });
        hud.request(Command::Present(
            scene(PillState::Ready),
            Some(HudContext::default()),
        ))
        .unwrap();
        hud.request(Command::Present(s.clone(), Some(HudContext::default())))
            .unwrap();
        let canvas = hud.windows.canvas.as_ref().unwrap();
        assert!(canvas.pixel(112, 120).unwrap().alpha() > 0);
        assert!(canvas.pixel(20, 250).unwrap().alpha() > 0);
        label_sizes.insert(
            canvas
                .pixels()
                .iter()
                .skip(360 * 320)
                .filter(|p| p.alpha() > 100)
                .count(),
        );
    }
    assert!(label_sizes.len() > 1);
}

#[test]
fn stop_delivered_in_poll_after_dpi_redraw() {
    let mut hud = live_hud();
    let mut events = hud.events.stream();
    hud.windows.dock = Some(Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    });
    show(&mut hud, review_state());
    let stop = click(hud.layout.as_ref().unwrap().stop);
    hud.windows.dpi = Some(144);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
    assert_eq!(hud.layout.as_ref().unwrap().scale, 1.5);
    hud.windows.inputs.push(stop);
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
}

#[test]
fn partial_hide_recovers_both_surfaces_once_on_restore_or_present() {
    for restore in [false, true] {
        let mut hud = live_hud();
        show(&mut hud, PillState::Editing);
        hud.windows.fail_hide = true;
        assert!(hud.request(Command::Hide).is_err());
        if restore {
            hud.request(Command::Restore).unwrap();
        } else {
            show(&mut hud, PillState::Editing);
        }
        assert!(hud.windows.visible && hud.windows.editing);
        hud.poll().unwrap();
        assert_eq!(hud.windows.maps, 2);
    }
}

#[test]
fn capture_must_hide_again_after_either_visibility_transition_fails() {
    for failed_show in [false, true] {
        let mut hud = live_hud();
        show(&mut hud, PillState::Ready);
        if failed_show {
            hud.request(Command::Hide).unwrap();
            hud.windows.fail_remap = true;
            assert!(hud.request(Command::Restore).is_err());
        } else {
            hud.windows.fail_hide = true;
            assert!(hud.request(Command::Hide).is_err());
        }
        // A second backend failure must reach the capture caller.
        hud.windows.fail_hide = true;
        assert!(hud.request(Command::Hide).is_err());
        hud.request(Command::Hide).unwrap();
        hud.poll().unwrap();
        assert!(!hud.windows.visible);
        hud.request(Command::Restore).unwrap();
        assert!(hud.windows.visible);
        assert_eq!(hud.windows.maps, 2);
    }
}

#[test]
fn failed_remap_retries_without_another_capture() {
    for polling in [false, true] {
        let mut hud = live_hud();
        show(&mut hud, PillState::Editing);
        hud.request(Command::Hide).unwrap();
        hud.windows.fail_remap = true;
        assert!(hud.request(Command::Restore).is_err());
        assert!(!hud.windows.visible && hud.pending_remap);
        assert_eq!(hud.hidden, 0);
        if polling {
            hud.poll().unwrap();
        } else {
            hud.present(scene(PillState::Editing), true).unwrap();
        }
        assert!(hud.windows.visible && hud.windows.editing && hud.mapped && !hud.pending_remap);
        assert_eq!(hud.hidden, 0);
    }
}

#[test]
fn retry_uploads_cleared_canvas_after_draw_error() {
    let mut hud = live_hud();
    let mut marked = scene(PillState::Ready);
    marked.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -260,
            y: 130,
            width: 55,
            height: 32,
        },
    });
    hud.present(marked, true).unwrap();
    assert!(has_marks(hud.windows.canvas.as_ref().unwrap()));
    hud.windows.fail_draw = true;
    assert!(hud.present(scene(PillState::Ready), true).is_err());
    hud.present(scene(PillState::Ready), true).unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn drag_is_discrete_on_full_frames_and_expires_with_phase() {
    let mut hud = live_hud();
    hud.windows.full_frames_only = true;
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Phase(HudPhase::Dragging));
    for n in 0..6 {
        feedback(
            &hud,
            7,
            n + 2,
            HudCueKind::Drag {
                from: (-250, 180),
                to: (-100 + n as i32, 250),
            },
        );
        tokio::time::advance(FRAME).await;
        hud.poll().unwrap();
    }
    assert_eq!(hud.windows.canvas_updates, 2);
    assert_eq!(hud.animation.phase(), Some(HudPhase::Dragging));
    tokio::time::advance(Duration::from_secs(4)).await;
    hud.poll().unwrap();
    assert_eq!(hud.animation.phase(), None);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
    let expected = hud
        .renderer
        .pill(
            &PillState::Running,
            hud.layout.as_ref().unwrap(),
            "open calendar",
            None,
        )
        .unwrap();
    assert_eq!(hud.pill.as_ref().unwrap().data(), expected.data());
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn root_click_distinguishes_old_stop_from_new_confirm() {
    let mut hud = live_hud();
    let mut events = hud.events.stream();
    hud.windows.dock = Some(Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    });
    show(&mut hud, review_state());
    let old = hud.layout.as_ref().unwrap().bounds;
    let stop = center(hud.layout.as_ref().unwrap().stop.unwrap());
    hud.windows.dpi = Some(144);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
    let new = hud.layout.as_ref().unwrap().bounds;
    let press = |b: Rect, local: (i32, i32)| UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root: (b.x + local.0, b.y + local.1),
        time: 7,
        predates: false,
    };
    hud.windows.inputs.push(press(old, stop));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs.push(press(
        new,
        center(hud.layout.as_ref().unwrap().confirm.unwrap()),
    ));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 132)
    );
}

#[tokio::test(start_paused = true)]
async fn retirement_clears_active_and_pending_cues_before_next_scene() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Click { at: (-100, 230) });
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.animation.active());
    feedback(&hud, 7, 2, HudCueKind::Shortcut("Ctrl+A".into()));
    hud.shared.minimum_generation.store(8, Ordering::Release);
    hud.poll().unwrap();
    assert!(!hud.animation.active());
    assert!(hud.shared.feedback.lock().unwrap().drain(8).is_empty());
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn old_stop_is_guarded_when_redock_keeps_the_same_window_origin() {
    let mut hud = live_hud();
    let mut events = hud.events.stream();
    let host = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    hud.windows.dock = Some(host);
    show(&mut hud, review_state());
    let old = hud.layout.as_ref().unwrap().bounds;
    let local = center(hud.layout.as_ref().unwrap().stop.unwrap());
    hud.windows.dpi = Some(144);
    let shift = old.x - hud.layout(&scene(review_state()), SCREEN).unwrap().bounds.x;
    hud.windows.dock = Some(Rect { x: shift, ..host });
    hud.windows.server_time = Some(8);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
    tokio::time::advance(LAYOUT_SETTLE).await;
    let new = hud.layout.as_ref().unwrap();
    assert_eq!(new.bounds.x, old.x);
    assert!(!new.stop.unwrap().contains(local.0, local.1));
    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root: (old.x + local.0, old.y + local.1),
        time: 7,
        predates: false,
    });
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
}

fn live_on(width: u32, dpi: u32) -> Hud<TestSurfaces> {
    let mut hud = live_hud();
    hud.windows.dock = Some(Rect {
        x: 0,
        y: 0,
        width,
        height: 600,
    });
    hud.windows.dpi = Some(dpi);
    hud
}

fn redraw(hud: &mut Hud<TestSurfaces>, dpi: u32) {
    hud.windows.dpi = Some(dpi);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();
}

#[test]
fn wayland_ready_pill_drag_snaps_once_and_stop_tracks_the_visible_pill() {
    let mut hud = live_on(1280, 96);
    hud.windows.dock.as_mut().unwrap().height = 720;
    show(&mut hud, PillState::Ready);
    let mut actions = hud.shared.actions.stream();
    let mut events = hud.events.stream();
    let initial = hud.windows.pill_bounds.unwrap();
    let mut press_stop = |hud: &mut Hud<TestSurfaces>| {
        let (x, y) = center(hud.displayed.unwrap().stop.unwrap().1);
        hud.windows.inputs = vec![UiInput::PillPress(x, y)];
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::StopClicked
        );
        assert!(!hud.chrome.dragging());
    };
    press_stop(&mut hud);
    hud.windows.inputs = vec![UiInput::PillPress(603, 40), UiInput::Motion(633, 80)];
    hud.poll().unwrap();
    assert_ne!(hud.windows.pill_bounds, Some(initial));
    press_stop(&mut hud);
    assert_eq!(hud.windows.pill_bounds, Some(initial));

    hud.windows.inputs = vec![UiInput::Release(633, 80), UiInput::PillPress(603, 40)];
    for step in 1..=8 {
        let (dx, dy) = (242 * step / 8, 40 * step);
        hud.windows.inputs.push(UiInput::Motion(603 + dx, 40 + dy));
        hud.poll().unwrap();
        let moved = hud.windows.pill_bounds.unwrap();
        assert_eq!((moved.x, moved.y), (initial.x + dx, initial.y + dy));
        assert!(!hud.chrome.open);
    }
    assert!(actions.next().now_or_never().is_none());
    hud.windows.inputs.push(UiInput::Release(845, 360));
    hud.poll().unwrap();
    assert!(!hud.chrome.open);
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::SetHudAnchor(HudAnchor::MiddleRight)))
    );
    assert!(actions.next().now_or_never().is_none());
    let dock = hud.windows.pill_bounds.unwrap();
    assert_eq!((dock.x + dock.width as i32, dock.y), (1280, 338));
    press_stop(&mut hud);
    assert!(events.next().now_or_never().is_none());
}

#[test]
fn pill_body_waits_for_release_and_latches_the_scaled_drag_threshold() {
    let mut hud = live_on(1200, 192);
    show(&mut hud, PillState::Paused);
    let mut events = hud.events.stream();
    let mut actions = hud.shared.actions.stream();
    let b = hud.windows.pill_bounds.unwrap();
    let (x, y) = (b.x + 88, b.y + 44);
    let down = || UiInput::Click(88, 44, InputSource::Physical, Instant::now());

    // AppKit and Win32 pair down events in opposite orders. Wayland sends one.
    for inputs in [
        vec![UiInput::Press(x, y), down()],
        vec![down(), UiInput::Press(x, y)],
        vec![UiInput::PillPress(x, y)],
    ] {
        let was_open = hud.chrome.open;
        hud.windows.inputs = inputs;
        hud.poll().unwrap();
        assert_eq!(hud.chrome.open, was_open);
        hud.windows.inputs = vec![
            UiInput::Motion(x + 6, y + 8),
            UiInput::Release(x + 6, y + 8),
        ];
        hud.poll().unwrap();
        assert_ne!(hud.chrome.open, was_open);
        assert!(actions.next().now_or_never().is_none());
    }

    hud.windows.inputs = vec![
        UiInput::Press(x, y),
        down(),
        UiInput::Motion(x + 11, y),
        UiInput::Release(x, y),
    ];
    hud.poll().unwrap();
    assert!(!hud.chrome.open);
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::SetHudAnchor(HudAnchor::TopLeft)))
    );
    assert!(actions.next().now_or_never().is_none());
    assert!(events.next().now_or_never().is_none());
}

#[test]
fn pill_tracks_the_pointer_and_snaps_to_six_usable_area_anchors() {
    use HudAnchor::*;
    let mut hud = live_on(1600, 96);
    let host = Rect {
        x: -1250,
        y: -220,
        width: 960,
        height: 540,
    };
    hud.options.monitor_id = Some("selected".into());
    hud.windows.monitors = vec![
        crate::desktop::MonitorInfo {
            id: "primary".into(),
            bounds: SCREEN,
            scale_factor: 1.,
            primary: true,
            work_area: None,
        },
        crate::desktop::MonitorInfo {
            id: "selected".into(),
            bounds: Rect {
                x: -1300,
                y: -260,
                width: 1100,
                height: 660,
            },
            scale_factor: 1.,
            primary: false,
            work_area: Some(host),
        },
    ];
    show(&mut hud, PillState::Ready);
    let mut actions = hud.shared.actions.stream();
    let initial = hud.windows.pill_bounds.unwrap();
    let stop = hud.layout.as_ref().unwrap().stop;
    let right = -290 - initial.width as i32;
    let bottom = 320 - initial.height as i32;
    assert_eq!(initial.x, host.x + (960 - initial.width as i32) / 2);
    assert_eq!(initial.y, -202);

    for (x, y, anchor, left, top) in [
        (i32::MIN, i32::MIN, TopLeft, host.x, -202),
        (i32::MAX, -200, TopRight, right, -202),
        (-771, 50, MiddleLeft, host.x, 28),
        (-770, 50, MiddleRight, right, 28),
        (-1300, 500, BottomLeft, host.x, bottom),
        (i32::MAX, i32::MAX, BottomRight, right, bottom),
    ] {
        let b = hud.windows.pill_bounds.unwrap();
        hud.windows.inputs = vec![UiInput::Press(b.x + 44, b.y + 22), UiInput::Motion(x, y)];
        hud.poll().unwrap();
        let moved = hud.windows.pill_bounds.unwrap();
        assert_eq!(moved.x, x.saturating_sub(44).clamp(host.x, right));
        assert_eq!(moved.y, y.saturating_sub(22).clamp(host.y, bottom));
        assert_eq!(hud.layout.as_ref().unwrap().stop, stop);
        assert!(actions.next().now_or_never().is_none());
        hud.windows.inputs = vec![UiInput::Release(x, y), UiInput::CancelDrag];
        hud.poll().unwrap();
        assert_eq!(
            actions.next().now_or_never(),
            Some(Some(PanelAction::SetHudAnchor(anchor)))
        );
        assert!(actions.next().now_or_never().is_none());
        assert!(!hud.chrome.open);
        let docked = Rect {
            x: left,
            y: top,
            ..initial
        };
        assert_eq!(hud.windows.pill_bounds, Some(docked));
        hud.request(Command::Anchor(anchor)).unwrap();
        assert_eq!(hud.windows.pill_bounds, Some(docked));
    }
}

#[test]
fn clean_recording_keeps_annotations_local_and_failed_sharing_does_not_retry_passive() {
    let mut hud = live_hud();
    hud.windows.excluded = true;
    hud.options.share_annotations = true;
    let mut marked = scene(PillState::Running);
    marked.shapes.push(OverlayShape::Circle {
        center: NormPoint { x: 0.5, y: 0.5 },
        radius_px: 12.,
    });
    hud.windows.clean_recording = true;
    hud.present_context(marked.clone(), Some(HudContext::default()))
        .unwrap();
    assert!(hud.passive.is_none() && !hud.deferred);
    assert!(has_marks(hud.windows.canvas.as_ref().unwrap()));

    hud.windows.clean_recording = false;
    hud.windows.fail_draw = true;
    assert!(
        hud.present_context(marked, Some(HudContext::default()))
            .is_err()
    );
    assert!(hud.passive.is_none());
    hud.poll().unwrap();
    assert!(!hud.windows.sharing && !hud.deferred);
    assert!(has_marks(hud.windows.canvas.as_ref().unwrap()));
}

fn guide_layer(lifecycle: AnnotationLifecycle) -> AnnotationLayer {
    let source_bounds = Rect {
        x: -300,
        y: 180,
        width: 101,
        height: 101,
    };
    let rect = NormalizedRect {
        top_left: NormPoint { x: 0.1, y: 0.2 },
        bottom_right: NormPoint { x: 0.6, y: 0.8 },
    };
    AnnotationLayer {
        owner: AnnotationOwner::Session,
        source_observation: Some(crate::desktop::ObservationRef {
            surface_id: 1,
            observation_id: 17.try_into().unwrap(),
        }),
        source_bounds,
        topology_revision: Some(7),
        shapes: vec![
            rect.resolve(source_bounds).unwrap(),
            OverlayShape::Circle {
                center: NormPoint { x: 0.8, y: 0.5 },
                radius_px: 8.,
            },
        ],
        lifecycle,
    }
}

#[tokio::test]
async fn guide_keeps_its_source_through_finish_repaint_switch_and_append() {
    let (overlay, mut hud, rx) = queued_hud();
    let layer = guide_layer(AnnotationLifecycle::UntilCleared);
    let mut ctx = HudContext {
        annotations: Some(Arc::new(layer.clone())),
        ..Default::default()
    };
    let mut other = scene(PillState::Running);
    other.bounds = Rect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    hud.present_context(other.clone(), Some(ctx.clone()))
        .unwrap();
    let marks = hud.windows.canvas.clone().unwrap();
    assert!(marks.pixel(30, 230).unwrap().alpha() > 0); // resolved left edge
    assert!(marks.pixel(80, 230).unwrap().alpha() > 0); // inclusive right edge
    assert!(marks.pixel(108, 230).unwrap().alpha() > 0); // physical radius

    other.pill = PillState::Ready;
    let mut finish = overlay.finish_hud(other.clone(), HudContext::default());
    assert!(finish.as_mut().now_or_never().is_none());
    let (command, done) = rx.try_recv().unwrap();
    done(hud.request(command));
    finish.await.unwrap();
    assert_eq!(hud.context.annotations.as_deref(), Some(&layer));
    redraw(&mut hud, 144);
    other.bounds = Rect {
        x: -150,
        width: 150,
        ..SCREEN
    };
    hud.present_context(other.clone(), Some(ctx.clone()))
        .unwrap();
    assert_eq!(hud.scene.as_ref().unwrap().bounds, layer.source_bounds);
    assert_eq!(
        hud.windows.canvas.as_ref().unwrap().pixel(108, 230),
        marks.pixel(108, 230)
    );

    let legacy = Rect {
        x: -180,
        y: 300,
        width: 30,
        height: 25,
    };
    Arc::make_mut(ctx.annotations.as_mut().unwrap())
        .shapes
        .push(OverlayShape::Box { bounds: legacy });
    hud.present_context(other.clone(), Some(ctx)).unwrap();
    let appended = hud.windows.canvas.as_ref().unwrap();
    assert!(appended.pixel(140, 310).unwrap().alpha() > 0);
    assert_eq!(appended.pixel(30, 230), marks.pixel(30, 230));
    hud.present_context(other, Some(HudContext::default()))
        .unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[test]
fn hover_clear_requires_a_native_hit_on_the_current_layer() {
    let mut hud = live_hud();
    let mut ctx = HudContext {
        annotations: Some(Arc::new(guide_layer(AnnotationLifecycle::ClearOnHover))),
        ..Default::default()
    };
    let ready = scene(PillState::Ready);
    hud.present_context(ready.clone(), Some(ctx.clone()))
        .unwrap();
    hud.windows.inputs.push(UiInput::Motion(-270, 220));
    for cursor in [None, Some((-295, 190)), Some((-160, 220))] {
        hud.windows.pointer = cursor;
        hud.poll().unwrap();
        assert!(has_marks(hud.windows.canvas.as_ref().unwrap()));
    }
    hud.windows.pointer = Some((-270, 220));
    hud.poll().unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
    hud.windows.pointer = None;
    hud.request(Command::Finish(ready.clone(), ctx.clone()))
        .unwrap();
    redraw(&mut hud, 120);
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));

    let layer = Arc::make_mut(ctx.annotations.as_mut().unwrap());
    layer.shapes.push(OverlayShape::Box {
        bounds: layer.source_bounds,
    });
    hud.present_context(ready.clone(), Some(ctx.clone()))
        .unwrap();
    assert_eq!(hud.scene.as_ref().unwrap().shapes.len(), 1);
    hud.windows.dock = Some(Rect {
        width: 319,
        ..SCREEN
    });
    redraw(&mut hud, 120);
    hud.windows.pointer = Some((-270, 220));
    hud.poll().unwrap();
    assert!(has_marks(hud.windows.canvas.as_ref().unwrap()));
    Arc::make_mut(ctx.annotations.as_mut().unwrap()).topology_revision = Some(8);
    hud.present_context(ready, Some(ctx)).unwrap();
    hud.poll().unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[test]
fn pointer_hint_checks_the_output_and_replaces_the_ring_without_recording_it() {
    let mut hud = live_hud();
    let running = scene(PillState::Running);
    let layer = guide_layer(AnnotationLifecycle::UntilCleared);
    let hint = crate::host::PointerHint {
        source: layer.source_observation.unwrap(),
        display_id: "test".into(),
        bounds: SCREEN,
        topology_revision: 7,
        point: NormPoint { x: 0.75, y: 0.75 },
        ttl_ms: 500,
    };
    let mut ctx = HudContext {
        annotations: Some(Arc::new(layer)),
        ..Default::default()
    };
    hud.present_context(running.clone(), Some(ctx.clone()))
        .unwrap();
    let clean = hud.windows.canvas.clone().unwrap();
    ctx.pointer_hint = Some(hint.clone());
    hud.present_context(running.clone(), Some(ctx.clone()))
        .unwrap();
    let marked = hud.windows.canvas.as_ref().unwrap();
    assert!(marked.pixel(249, 359).unwrap().blue() > 200);
    assert_eq!(marked.pixel(239, 359), clean.pixel(239, 359));
    assert_eq!(
        hud.canvas.as_ref().unwrap().recording_pixels().data(),
        clean.data()
    );
    // When the recording backend sees the desktop directly it cannot
    // subtract a local ring, so suppress that cue while recording the HUD.
    let mut panel = QuickPanel::default();
    panel.recording.state = crate::recording::RecordingState::Recording;
    panel.recording.include_hud = true;
    hud.request(Command::Panel(Box::new(panel))).unwrap();
    assert_eq!(
        hud.windows.canvas.as_ref().unwrap().pixel(249, 359),
        clean.pixel(249, 359)
    );
    hud.request(Command::Panel(Box::default())).unwrap();
    ctx.pointing_cue = Some(NormPoint { x: 0.5, y: 0.5 });
    hud.present_context(running.clone(), Some(ctx.clone()))
        .unwrap();
    let physical = hud.windows.canvas.as_ref().unwrap();
    assert_eq!(physical.pixel(249, 359), clean.pixel(249, 359));
    assert!(physical.pixel(170, 240).unwrap().blue() > 200);
    assert_eq!(physical.pixel(80, 230), clean.pixel(80, 230));
    ctx.pointing_cue = None;
    for stale in [
        Some(crate::host::PointerHint {
            ttl_ms: 0,
            ..hint.clone()
        }),
        Some(crate::host::PointerHint {
            topology_revision: 6,
            ..hint.clone()
        }),
        Some(crate::host::PointerHint {
            display_id: "other".into(),
            ..hint.clone()
        }),
        Some(crate::host::PointerHint {
            bounds: Rect { x: 0, ..SCREEN },
            ..hint
        }),
        None,
    ] {
        ctx.pointer_hint = stale;
        hud.present_context(running.clone(), Some(ctx.clone()))
            .unwrap();
        assert_eq!(hud.windows.canvas.as_ref().unwrap().data(), clean.data());
    }
}

#[test]
fn pointing_ring_is_painted_only_on_the_excluded_canvas() {
    let mut hud = live_on(960, 96);
    hud.windows.excluded = true;
    hud.options.share_annotations = true;
    let mut marked = scene(PillState::Running);
    marked.shapes.push(OverlayShape::Circle {
        center: NormPoint { x: 0.1, y: 0.8 },
        radius_px: 12.,
    });
    let mut context = HudContext::default();
    hud.present_context(marked.clone(), Some(context.clone()))
        .unwrap();
    let passive = hud.passive.clone().unwrap();
    assert!(has_marks(&passive));
    let local = hud.windows.canvas.clone().unwrap();
    context.pointing_cue = Some(NormPoint { x: 0.5, y: 0.5 });
    hud.present_context(marked.clone(), Some(context.clone()))
        .unwrap();
    assert!(hud.passive.as_ref().unwrap().data() == passive.data());
    assert!(hud.windows.canvas.as_ref().unwrap().data() != local.data());
    context.pointing_cue = None;
    hud.present_context(marked, Some(context)).unwrap();
    assert!(hud.windows.canvas.as_ref().unwrap().data() == local.data());
}

#[tokio::test]
async fn offscreen_guide_and_sharing_preview_cannot_ack_a_live_subscriber() {
    let preview = FakeOverlay::new();
    let layer = Arc::new(guide_layer(AnnotationLifecycle::UntilCleared));
    let ctx = HudContext {
        annotations: Some(layer.clone()),
        frame_tap: FrameTapState::Sharing,
        ..Default::default()
    };
    preview
        .present_hud(scene(PillState::Running), ctx)
        .await
        .unwrap();
    assert!(preview.render().unwrap().unwrap().layout.sharing);
    assert!(preview.set_frame_tap(FrameTapState::Sharing).await.is_err());
    preview.set_frame_tap(FrameTapState::Revoked).await.unwrap();
    assert!(!preview.render().unwrap().unwrap().layout.sharing);
    preview
        .finish_hud(scene(PillState::Ready), HudContext::default())
        .await
        .unwrap();
    assert_eq!(preview.scene().unwrap().bounds, layer.source_bounds);
}

#[tokio::test]
async fn frame_tap_ack_follows_a_visible_upload_and_revocation_restores_tray_only() {
    let (overlay, mut hud, rx) = queued_hud();
    hud.options.style = HudStyle::TrayOnly;
    hud.chrome.tray = TrayAvailability::Available;
    show(&mut hud, PillState::Ready);
    assert!(!overlay.is_visible_surface());
    let mut sharing = overlay.set_frame_tap(FrameTapState::Sharing);
    assert!(sharing.as_mut().now_or_never().is_none());
    let (command, done) = rx.try_recv().unwrap();
    assert_eq!(hud.windows.confirmed_upload, None);
    let result = hud.request(command);
    assert!(overlay.is_visible_surface());
    assert_eq!(hud.windows.confirmed_upload, Some(hud.windows.uploads));
    assert!(
        hud.pill
            .as_ref()
            .unwrap()
            .pixels()
            .iter()
            .any(|p| (p.red(), p.green(), p.blue()) == (255, 211, 148))
    );
    assert!(sharing.as_mut().now_or_never().is_none());
    done(result);
    sharing.await.unwrap();
    show(&mut hud, PillState::Running);
    assert!(hud.context.sharing());
    hud.request(Command::FrameTap(FrameTapState::Revoked))
        .unwrap();
    assert!(!overlay.is_visible_surface());
    assert!(!hud.context.sharing());
    assert_eq!(hud.pill.as_ref().unwrap().width(), 1);
    assert!(
        NoopOverlay::new()
            .set_frame_tap(FrameTapState::Sharing)
            .await
            .is_err()
    );
}

#[test]
fn frame_tap_fails_closed_on_hide_draw_map_and_visibility_failure() {
    let mut hud = live_hud();
    let share = || Command::FrameTap(FrameTapState::Sharing);
    hud.windows.fail_remap = true;
    assert!(hud.request(share()).is_err());
    hud.poll().unwrap();
    let quiet = hud.pill.clone().unwrap();
    assert!(!hud.context.sharing() && !hud.layout.as_ref().unwrap().sharing);
    hud.windows.fail_draw = true;
    assert!(hud.request(share()).is_err());
    hud.windows.fail_visibility = true;
    assert!(hud.request(share()).is_err());
    hud.request(Command::Hide).unwrap();
    assert!(hud.request(share()).is_err());
    hud.request(Command::Restore).unwrap();
    hud.poll().unwrap();
    assert_eq!(hud.windows.confirmed_upload, None);
    assert_eq!(hud.pill.as_ref().unwrap().data(), quiet.data());
    assert!(!hud.context.sharing());
}

#[test]
fn frame_tap_is_independent_of_recording_and_clears_on_pause_review_and_stop() {
    let mut hud = live_hud();
    hud.chrome.model.recording.state = crate::recording::RecordingState::Recording;
    show(&mut hud, PillState::Running);
    let rec = hud.pill.clone().unwrap();
    let ctx = HudContext {
        frame_tap: FrameTapState::Sharing,
        ..Default::default()
    };
    hud.present_context(scene(PillState::Running), Some(ctx.clone()))
        .unwrap();
    let layout = hud.layout.as_ref().unwrap();
    assert!(layout.recording.is_some() && layout.sharing);
    assert!(hud.pill.as_ref().unwrap().height() > rec.height());
    show(&mut hud, PillState::Running);
    assert_eq!(hud.pill.as_ref().unwrap().data(), rec.data());
    for state in [PillState::Paused, review_state(), PillState::Terminated] {
        hud.request(Command::FrameTap(FrameTapState::Sharing))
            .unwrap();
        hud.present_context(scene(state), Some(ctx.clone()))
            .unwrap();
        assert!(!hud.context.sharing() && !hud.layout.as_ref().unwrap().sharing);
        assert!(
            hud.request(Command::FrameTap(FrameTapState::Sharing))
                .is_err()
        );
        show(&mut hud, PillState::Running);
        assert_eq!(hud.pill.as_ref().unwrap().data(), rec.data());
    }
    hud.request(Command::FrameTap(FrameTapState::Sharing))
        .unwrap();
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().stop));
    hud.poll().unwrap();
    assert!(!hud.context.sharing());
    assert_eq!(hud.pill.as_ref().unwrap().data(), rec.data());
}

#[test]
fn passive_marks_change_the_local_sheet_without_replacing_the_pill_or_rec() {
    let mut hud = live_on(960, 96);
    hud.windows.excluded = true;
    hud.options.share_annotations = true;
    hud.chrome.model.recording.state = crate::recording::RecordingState::Recording;
    show(&mut hud, PillState::Running);
    hud.request(Command::TogglePanel).unwrap();
    let pill = hud.pill.clone().unwrap();
    let sheet = hud.chrome.view.as_ref().unwrap().pixels.clone();
    let mut marked = scene(PillState::Running);
    marked.shapes.push(OverlayShape::Circle {
        center: NormPoint { x: 0.5, y: 0.5 },
        radius_px: 12.,
    });
    hud.present_context(marked, Some(hud.context.clone()))
        .unwrap();
    assert!(hud.windows.sharing);
    assert!(pill.data() == hud.pill.as_ref().unwrap().data());
    assert!(sheet.data() != hud.chrome.view.as_ref().unwrap().pixels.data());
    hud.request(Command::Hide).unwrap();
    assert!(!hud.windows.visible);
    show(&mut hud, PillState::Running);
    hud.request(Command::Restore).unwrap();
    assert!(!hud.windows.sharing);
    assert!(sheet.data() == hud.chrome.view.as_ref().unwrap().pixels.data());
}

#[test]
fn paused_sheet_replaces_the_reason_without_displacing_narrow_controls() {
    use crate::control::{PauseCause, ReviewRejection};
    let mut hud = live_on(320, 96);
    hud.options.locale = Locale::De;
    show(&mut hud, PillState::Paused);
    hud.request(Command::TogglePanel).unwrap();
    let original = hud.layout.as_ref().unwrap();
    let controls = (
        original.bounds,
        original.resume.unwrap(),
        original.stop.unwrap(),
    );
    let sheet = |hud: &Hud<TestSurfaces>| hud.chrome.view.as_ref().unwrap().pixels.clone();
    let plain = sheet(&hud);
    let mut previous = plain.clone();
    for cause in [
        PauseCause::PhysicalTakeover,
        PauseCause::ExternalInput,
        PauseCause::Review(ReviewRejection::FocusChanged),
        PauseCause::Review(ReviewRejection::EntryBlocked),
    ] {
        hud.present_context(
            scene(PillState::Paused),
            Some(HudContext {
                generation_id: 7,
                pause_cause: Some(cause),
                ..Default::default()
            }),
        )
        .unwrap();
        let current = sheet(&hud);
        assert!(current.data() != previous.data(), "{cause:?}");
        let layout = hud.layout.as_ref().unwrap();
        assert_eq!(
            (layout.bounds, layout.resume.unwrap(), layout.stop.unwrap()),
            controls
        );
        previous = current;
    }
    show(&mut hud, PillState::Paused);
    assert!(sheet(&hud).data() == plain.data());
    // The tray snapshot can lag the acknowledged resume.
    hud.request(Command::Panel(Box::new(QuickPanel {
        session_state: Some(crate::control::SessionState::Paused),
        ..Default::default()
    })))
    .unwrap();
    show(&mut hud, PillState::Ready);
    assert!(
        hud.chrome
            .view
            .as_ref()
            .unwrap()
            .targets()
            .any(|(_, t)| *t == panel::PanelTarget::Action(PanelAction::Pause))
    );
}

#[test]
fn pill_cancel_focus_loss_and_stop_restore_the_previous_dock() {
    let mut hud = live_on(960, 96);
    show(&mut hud, PillState::Running);
    let mut events = hud.events.stream();
    let mut actions = hud.shared.actions.stream();
    let b = hud.windows.pill_bounds.unwrap();
    hud.windows.inputs = vec![
        UiInput::Press(b.x + 44, b.y + 22),
        UiInput::Release(50, 540),
    ];
    hud.poll().unwrap();
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::SetHudAnchor(HudAnchor::BottomLeft)))
    );
    let dock = hud.windows.pill_bounds.unwrap();
    let stop = hud.layout.as_ref().unwrap().stop;
    for interrupt in [UiInput::CancelDrag, UiInput::FocusLost, click(stop)] {
        let stopping = matches!(interrupt, UiInput::Click(..));
        hud.windows.inputs = vec![
            UiInput::Press(dock.x + 44, dock.y + 22),
            UiInput::Motion(700, 60),
        ];
        hud.poll().unwrap();
        assert_ne!(hud.windows.pill_bounds, Some(dock));
        hud.windows.inputs = vec![interrupt];
        hud.poll().unwrap();
        assert_eq!(hud.windows.pill_bounds, Some(dock));
        if stopping {
            assert_eq!(
                events.next().now_or_never().unwrap().unwrap().unwrap(),
                OverlayEvent::StopClicked
            );
        }
        hud.windows.inputs = vec![UiInput::Release(700, 60)];
        hud.poll().unwrap();
        assert!(!hud.chrome.open);
        assert!(events.next().now_or_never().is_none());
        assert!(actions.next().now_or_never().is_none());
    }
}

#[test]
fn stale_paired_down_cannot_drag_or_suppress_an_independent_body_click() {
    let mut hud = live_on(960, 96);
    hud.windows.server_time = Some(200);
    show(&mut hud, PillState::Ready);
    let mut actions = hud.shared.actions.stream();
    let b = hud.windows.pill_bounds.unwrap();
    let (x, y) = (b.x + 44, b.y + 22);
    hud.windows.inputs = vec![
        UiInput::Press(x, y),
        UiInput::RootClick {
            source: InputSource::Physical,
            local: (44, 22),
            root: (x, y),
            time: 199,
            predates: true,
        },
        UiInput::Release(20, 540),
        UiInput::Click(44, 22, InputSource::Physical, Instant::now()),
    ];
    hud.poll().unwrap();
    assert!(actions.next().now_or_never().is_none());
    assert_eq!(hud.windows.pill_bounds, Some(b));
    assert!(hud.chrome.open);
}

#[test]
fn reverse_root_down_keeps_provenance_and_never_duplicates_stop() {
    let mut hud = live_on(960, 96);
    hud.windows.server_time = Some(200);
    show(&mut hud, PillState::Ready);
    let mut actions = hud.shared.actions.stream();
    let mut events = hud.events.stream();
    let layout = hud.layout.as_ref().unwrap();
    let b = layout.bounds;
    let stop = center(layout.stop.unwrap());
    let down = |local: (i32, i32), time| {
        let root = (b.x + local.0, b.y + local.1);
        [
            UiInput::RootClick {
                source: InputSource::Physical,
                local,
                root,
                time,
                predates: false,
            },
            UiInput::Press(root.0, root.1),
        ]
    };
    hud.windows.inputs.extend(down((44, 22), 199));
    hud.windows.inputs.push(UiInput::Release(900, 550));
    hud.poll().unwrap();
    assert!(actions.next().now_or_never().is_none());
    assert!(!hud.chrome.open);
    hud.windows.inputs.extend(down((44, 22), 201));
    hud.poll().unwrap();
    assert!(!hud.chrome.open);
    hud.windows
        .inputs
        .push(UiInput::Release(b.x + 44, b.y + 22));
    hud.poll().unwrap();
    assert!(hud.chrome.open);
    hud.windows.inputs.extend(down(stop, 202));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
}

#[test]
fn pill_controls_act_on_down_and_corners_never_arm_a_drag() {
    let mut hud = live_on(960, 96);
    let mut events = hud.events.stream();
    let mut actions = hud.shared.actions.stream();
    for (state, expected) in [
        (PillState::Ready, OverlayEvent::BeginEdit),
        (PillState::Paused, OverlayEvent::ResumeClicked),
        (PillState::Running, OverlayEvent::StopClicked),
    ] {
        show(&mut hud, state);
        let layout = hud.layout.as_ref().unwrap();
        let control = match expected {
            OverlayEvent::BeginEdit => layout.editor,
            OverlayEvent::ResumeClicked => layout.resume,
            _ => layout.stop,
        };
        let b = layout.bounds;
        let (x, y) = center(control.unwrap());
        hud.windows.inputs = vec![click(control), UiInput::Press(b.x + x, b.y + y)];
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            expected
        );
        hud.windows.inputs = vec![
            UiInput::Release(0, 500),
            UiInput::Press(b.x, b.y),
            UiInput::Release(0, 500),
        ];
        hud.poll().unwrap();
        assert_eq!(hud.windows.pill_bounds, Some(b));
        assert!(!hud.chrome.open);
        assert!(events.next().now_or_never().is_none());
        assert!(actions.next().now_or_never().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn review_interrupts_pill_drag_and_keeps_the_displaced_stop_and_confirm() {
    let mut hud = live_on(960, 96);
    let mut events = hud.events.stream();
    let mut actions = hud.shared.actions.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, PillState::Running);
    let initial = hud.windows.pill_bounds.unwrap();
    hud.windows.server_time = Some(200);
    hud.windows.inputs = vec![
        UiInput::Press(initial.x + 44, initial.y + 22),
        UiInput::Motion(80, 540),
    ];
    hud.poll().unwrap();
    let moved = hud.windows.pill_bounds.unwrap();
    let stop = center(hud.layout.as_ref().unwrap().stop.unwrap());
    let root = (moved.x + stop.0, moved.y + stop.1);

    hud.windows.server_time = Some(300);
    show(&mut hud, review_state());
    let card = hud.windows.pill_bounds.unwrap();
    let confirm = hud.layout.as_ref().unwrap().confirm;
    let (cx, cy) = center(confirm.unwrap());
    hud.windows.inputs = vec![
        UiInput::Release(card.x + cx, card.y + cy),
        UiInput::Press(root.0, root.1),
        UiInput::RootClick {
            source: InputSource::Physical,
            local: stop,
            root,
            time: 250,
            predates: true,
        },
        click(confirm),
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs = vec![
        UiInput::Press(card.x + cx, card.y + cy),
        click(confirm),
        UiInput::Motion(0, 500),
        UiInput::Release(0, 500),
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 132)
    );
    assert_eq!(hud.windows.pill_bounds, Some(card));
    show(&mut hud, PillState::Running);
    hud.windows.inputs = vec![UiInput::Release(80, 540)];
    hud.poll().unwrap();
    assert_eq!(hud.windows.pill_bounds, Some(initial));
    assert!(!hud.chrome.open);
    assert!(actions.next().now_or_never().is_none());
    assert!(events.next().now_or_never().is_none());
}

#[test]
fn composition_cancels_drag_and_never_crosses_edit_sessions() {
    let mut hud = live_on(960, 96);
    let mut actions = hud.shared.actions.stream();
    let mut events = hud.events.stream();
    show(&mut hud, PillState::Ready);
    let b = hud.windows.pill_bounds.unwrap();
    hud.windows.inputs = vec![UiInput::Press(b.x + 44, b.y + 22), UiInput::Motion(60, 500)];
    hud.poll().unwrap();
    show(&mut hud, PillState::Editing);
    let edit = |text: &str| ImeEdit {
        text: text.into(),
        selected: Some(text.len()..text.len()),
        replacement: None,
    };
    hud.windows.inputs = vec![
        UiInput::Text("draft".into()),
        UiInput::Redraw,
        UiInput::Preedit(edit("かな")),
        UiInput::Enter,
        UiInput::Release(60, 500),
    ];
    hud.poll().unwrap();
    assert_eq!(hud.marked, Some(edit("かな")));
    assert!(events.next().now_or_never().is_none());
    hud.request(Command::Hide).unwrap();
    hud.present_context(
        scene(PillState::Editing),
        Some(HudContext {
            generation_id: 8,
            ..Default::default()
        }),
    )
    .unwrap();
    hud.request(Command::Restore).unwrap();
    assert!(hud.command.is_empty() && hud.marked.is_none());
    hud.windows.inputs = vec![
        UiInput::Preedit(edit("ni")),
        UiInput::Escape,
        UiInput::Preedit(edit("hao")),
        UiInput::FocusLost,
        UiInput::CommitText(edit("好")),
        UiInput::Enter,
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::CancelEdit
    );
    assert!(!hud.windows.editing && hud.marked.is_none() && hud.command.is_empty());
    show(&mut hud, PillState::Ready);
    hud.windows.inputs = vec![UiInput::Release(60, 500), UiInput::CommitText(edit("好"))];
    hud.poll().unwrap();
    assert_eq!(hud.windows.pill_bounds, Some(b));
    assert!(!hud.chrome.open && hud.command.is_empty());
    assert!(events.next().now_or_never().is_none());
    assert!(actions.next().now_or_never().is_none());
}

#[test]
fn editor_entry_and_display_replacement_drop_pill_gestures() {
    let mut hud = live_on(960, 96);
    show(&mut hud, PillState::Ready);
    let mut actions = hud.shared.actions.stream();
    let mut events = hud.events.stream();
    let initial = hud.windows.pill_bounds.unwrap();
    let press = || UiInput::Press(initial.x + 44, initial.y + 22);
    hud.windows.inputs = vec![press(), UiInput::Motion(20, 550)];
    hud.poll().unwrap();
    show(&mut hud, PillState::Editing);
    let field = hud.windows.pill_bounds.unwrap();
    hud.windows.inputs = vec![
        UiInput::Release(20, 550),
        UiInput::Press(field.x + 44, field.y + 22),
        UiInput::Motion(20, 550),
    ];
    hud.poll().unwrap();
    assert_eq!(hud.windows.pill_bounds, Some(field));
    assert!(hud.windows.editing);
    show(&mut hud, PillState::Ready);
    hud.windows.inputs = vec![UiInput::Release(20, 550), press(), UiInput::Motion(20, 550)];
    hud.poll().unwrap();
    hud.windows.dock.as_mut().unwrap().x = -960;
    hud.windows.inputs = vec![UiInput::Redraw, UiInput::Release(20, 550)];
    hud.poll().unwrap();
    assert_eq!(hud.windows.pill_bounds.unwrap().x, initial.x - 960);
    assert!(!hud.chrome.open);
    assert!(events.next().now_or_never().is_none());
    assert!(actions.next().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn queued_cancel_cannot_confirm_after_same_origin_resize() {
    let mut hud = live_on(800, 192);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    let old = hud.layout.clone().unwrap();
    let stale = click(old.cancel);
    tokio::time::advance(Duration::from_millis(300)).await;
    hud.windows.dpi = Some(144);
    let shift = old.bounds.x - hud.layout(&scene(review_state()), SCREEN).unwrap().bounds.x;
    hud.windows.dock.as_mut().unwrap().x = shift;
    redraw(&mut hud, 144);
    let new = hud.layout.as_ref().unwrap();
    assert_eq!(old.bounds.x, new.bounds.x);
    hud.windows.inputs.extend([stale, click(new.confirm)]);
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn queued_editor_click_cannot_authorize_a_new_review() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, PillState::Running);
    let stale = click(hud.layout.as_ref().unwrap().editor);
    tokio::time::advance(Duration::from_millis(1)).await;
    show(&mut hud, review_state());
    hud.windows
        .inputs
        .extend([stale, click(hud.layout.as_ref().unwrap().confirm)]);
    tokio::time::advance(LAYOUT_SETTLE + Duration::from_secs(1)).await;
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().confirm));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 132)
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_local_cancel_cannot_dismiss_a_replacement_review() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    let cancel = click(hud.layout.as_ref().unwrap().cancel);
    tokio::time::advance(Duration::from_millis(1)).await;
    let mut replacement = review_state();
    let PillState::Reviewing(prompt) = &mut replacement else {
        unreachable!()
    };
    prompt.presentation_id += 1;
    show(&mut hud, replacement);
    tokio::time::advance(LAYOUT_SETTLE + Duration::from_millis(1)).await;
    hud.windows.inputs.push(cancel);
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().cancel));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::CancelClicked(32)
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_local_stop_survives_dpi_redraw_in_running_and_paused() {
    for pill in [PillState::Running, PillState::Paused] {
        let mut hud = live_on(1920, 96);
        let mut events = hud.events.stream();
        show(&mut hud, pill);
        let stop = click(hud.layout.as_ref().unwrap().stop);
        tokio::time::advance(Duration::from_millis(1)).await;
        redraw(&mut hud, 120);
        tokio::time::advance(LAYOUT_SETTLE + Duration::from_millis(1)).await;
        hud.windows.inputs.push(stop);
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::StopClicked
        );
        assert!(events.next().now_or_never().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn deliberate_local_confirmation_after_settle_is_not_old_stop() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    redraw(&mut hud, 144);
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().confirm));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 132)
    );
}

#[test]
fn editing_focus_retries_after_draw_or_remap_error() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Ready);
    hud.windows.fail_draw = true;
    assert!(hud.present(scene(PillState::Editing), true).is_err());
    assert_eq!(hud.windows.focus_calls, 0);
    hud.poll().unwrap();
    assert!(hud.windows.editing);
    hud.request(Command::Hide).unwrap();
    hud.windows.fail_focus = true;
    assert!(hud.request(Command::Restore).is_err());
    assert!(!hud.windows.editing);
    hud.poll().unwrap();
    assert!(hud.windows.editing);
    assert_eq!(hud.windows.focus_calls, 3);
}

#[tokio::test(start_paused = true)]
async fn expired_impacts_are_removed_before_the_first_remapped_frame() {
    let mut hud = live_hud();
    show(&mut hud, PillState::Running);
    feedback(&hud, 7, 1, HudCueKind::Click { at: (-100, 230) });
    feedback(&hud, 7, 2, HudCueKind::Shortcut("Ctrl+A".into()));
    tokio::time::advance(FRAME).await;
    hud.poll().unwrap();
    assert!(hud.animation.active());
    hud.request(Command::Hide).unwrap();
    hud.request(Command::Hide).unwrap();
    tokio::time::advance(Duration::from_secs(2)).await;
    hud.request(Command::Restore).unwrap();
    assert!(!hud.windows.visible);
    hud.request(Command::Restore).unwrap();
    assert!(hud.windows.visible && !hud.windows.stale_on_map);
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn x11_rejects_pre_presentation_clicks_even_after_settle_and_across_wrap() {
    for presented in [500u32, 3, u32::MAX - 1] {
        let mut hud = live_on(800, 192);
        let mut events = hud.events.stream();
        show(&mut hud, review_state());
        hud.windows.server_time = Some(presented);
        redraw(&mut hud, 144);
        let layout = hud.layout.as_ref().unwrap();
        let b = layout.bounds;
        let local = center(layout.confirm.unwrap());
        let click = |time, predates| UiInput::RootClick {
            source: InputSource::Physical,
            local,
            root: (b.x + local.0, b.y + local.1),
            time,
            predates,
        };
        tokio::time::advance(Duration::from_secs(1)).await;
        for stale in [
            click(presented.wrapping_sub(1), false),
            click(presented, true),
            click(presented.wrapping_add(249), false),
        ] {
            hud.windows.inputs.push(stale);
            hud.poll().unwrap();
            assert!(events.next().now_or_never().is_none());
        }
        hud.windows
            .inputs
            .push(click(presented.wrapping_add(250), false));
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            confirmation(32, 132)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_rejected_confirmation_leaves_confirm_and_cancel_available() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    tokio::time::advance(LAYOUT_SETTLE).await;
    let layout = hud.layout.as_ref().unwrap();
    let UiInput::Click(x, y, _, _) = click(layout.confirm) else {
        unreachable!()
    };
    hud.windows.inputs.extend([
        UiInput::Click(x, y, InputSource::Synthetic, Instant::now()),
        click(layout.confirm),
        click(layout.cancel),
    ]);
    hud.poll().unwrap();
    for verified in [false, true] {
        let OverlayEvent::ConfirmClicked(click) =
            events.next().now_or_never().unwrap().unwrap().unwrap()
        else {
            panic!("expected confirmation")
        };
        assert_eq!(click.verified_origin, verified);
    }
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::CancelClicked(32)
    );
}

#[tokio::test(start_paused = true)]
async fn changed_presentation_rearms_confirm_but_repainting_same_review_does_not() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, review_state());
    tokio::time::advance(LAYOUT_SETTLE).await;
    let mut state = review_state();
    let PillState::Reviewing(prompt) = &mut state else {
        unreachable!()
    };
    prompt.presentation_id = 133;
    show(&mut hud, state.clone());
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().confirm));
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
    tokio::time::advance(LAYOUT_SETTLE).await;
    show(&mut hud, state);
    hud.windows
        .inputs
        .push(click(hud.layout.as_ref().unwrap().confirm));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        confirmation(32, 133)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn queued_editor_click_cannot_cancel_a_new_review() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, PillState::Running);
    let old = hud.layout.as_ref().unwrap();
    let edit = center(old.editor.unwrap());
    let old_root = (old.bounds.x + edit.0, old.bounds.y + edit.1);
    hud.windows.server_time = Some(700);
    show(&mut hud, review_state());
    let current = hud.layout.as_ref().unwrap();
    let local = center(current.cancel.unwrap());
    let root = (current.bounds.x + local.0, current.bounds.y + local.1);
    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local: edit,
        root: old_root,
        time: 699,
        predates: true,
    });
    tokio::time::advance(Duration::from_secs(1)).await;
    for (time, predates) in [(699, false), (700, true)] {
        hud.windows.inputs.push(UiInput::RootClick {
            source: InputSource::Physical,
            local,
            root,
            time,
            predates,
        });
        hud.poll().unwrap();
        assert!(events.next().now_or_never().is_none());
    }
    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root,
        time: 701,
        predates: false,
    });
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::CancelClicked(32)
    );
}

#[test]
fn failed_redock_keeps_the_visible_stop_active() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    show(&mut hud, PillState::Running);
    let stop = click(hud.layout.as_ref().unwrap().stop);
    hud.windows.dpi = Some(144);
    hud.windows.fail_draw = true;
    hud.windows.inputs.push(UiInput::Redraw);
    assert!(hud.poll().is_err());
    hud.windows.inputs.push(stop);
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
}

#[test]
fn redraw_does_not_reopen_a_dismissed_editor() {
    for exit in [UiInput::FocusLost, UiInput::Escape] {
        let mut hud = live_hud();
        let mut events = hud.events.stream();
        show(&mut hud, PillState::Editing);
        hud.windows.inputs = vec![exit, UiInput::Redraw];
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::CancelEdit
        );
        assert!(!hud.desired_editing && !hud.focused_editing && !hud.windows.editing);
        assert_eq!(hud.windows.focus_calls, 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn stale_editor_click_does_not_resume_newly_paused_session() {
    for state in [PillState::Running, PillState::Ready] {
        let mut hud = live_on(1920, 96);
        hud.windows.dock.as_mut().unwrap().height = 1080;
        let mut events = hud.events.stream();
        hud.windows.server_time = Some(100);
        show(&mut hud, state);
        let local = center(hud.layout.as_ref().unwrap().editor.unwrap());
        let old = hud.layout.as_ref().unwrap();
        assert!(old.editor.unwrap().contains(local.0, local.1));
        let root = (old.bounds.x + local.0, old.bounds.y + local.1);
        hud.windows.server_time = Some(200);
        show(&mut hud, PillState::Paused);
        let press = |time| UiInput::RootClick {
            source: InputSource::Physical,
            local,
            root,
            time,
            predates: false,
        };
        hud.windows.inputs.push(press(150));
        hud.poll().unwrap();
        assert!(events.next().now_or_never().is_none());
        hud.windows.inputs.push(press(201));
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::ResumeClicked
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn consecutive_presentations_preserve_displaced_stop_until_drained() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, PillState::Running);
    let old = hud.layout.as_ref().unwrap().bounds;
    let stop = center(hud.layout.as_ref().unwrap().stop.unwrap());
    hud.windows.dock.as_mut().unwrap().width = 1280;
    hud.windows.server_time = Some(200);
    show(&mut hud, PillState::Running);
    hud.windows.server_time = Some(300);
    show(&mut hud, review_state());
    let new = hud.layout.as_ref().unwrap().bounds;
    let confirm = center(hud.layout.as_ref().unwrap().confirm.unwrap());
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs = vec![
        UiInput::RootClick {
            source: InputSource::Physical,
            local: confirm,
            root: (new.x + confirm.0, new.y + confirm.1),
            time: 250,
            predates: true,
        },
        UiInput::RootClick {
            source: InputSource::Physical,
            local: stop,
            root: (old.x + stop.0, old.y + stop.1),
            time: 199,
            predates: true,
        },
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    assert!(hud.prior_stops.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn two_displaced_docks_do_not_turn_intervening_editor_click_into_stop() {
    let mut hud = live_on(1280, 96);
    let mut events = hud.events.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, PillState::Running);
    let first = hud.layout.as_ref().unwrap();
    let stop = center(first.stop.unwrap());
    let offset = stop.0 - center(first.editor.unwrap()).0;
    assert!(first.stop.unwrap().contains(stop.0, stop.1));
    let root = (first.bounds.x + stop.0, first.bounds.y + stop.1);

    hud.windows.dock.as_mut().unwrap().x = offset;
    hud.windows.server_time = Some(200);
    show(&mut hud, PillState::Running);
    let middle = hud.layout.as_ref().unwrap();
    let middle_bounds = middle.bounds;
    let middle_editor = middle.editor.unwrap();
    let editor = (root.0 - middle_bounds.x, root.1 - middle_bounds.y);
    assert!(middle_editor.contains(editor.0, editor.1));

    hud.windows.dock.as_mut().unwrap().x = 4;
    hud.windows.server_time = Some(300);
    show(&mut hud, PillState::Running);
    let last = hud.layout.as_ref().unwrap();
    let current_stop_root = (last.bounds.x + stop.0, last.bounds.y + stop.1);
    let overlap_editor = (
        current_stop_root.0 - middle_bounds.x,
        current_stop_root.1 - middle_bounds.y,
    );
    assert!(middle_editor.contains(overlap_editor.0, overlap_editor.1));

    let press = |local, root, time| UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root,
        time,
        predates: true,
    };
    hud.windows.inputs.push(press(editor, root, 250));
    hud.windows
        .inputs
        .push(press(overlap_editor, current_stop_root, 250));
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());

    hud.windows.inputs.push(press(stop, root, 199));
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn stationary_stop_survives_review_id_change_before_new_marker() {
    let mut hud = live_on(1920, 96);
    let mut events = hud.events.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, review_state());

    let mut next = review_state();
    let PillState::Reviewing(prompt) = &mut next else {
        unreachable!()
    };
    prompt.review_id = 33;
    hud.windows.server_time = Some(200);
    show(&mut hud, next);

    let layout = hud.layout.as_ref().unwrap();
    let b = layout.bounds;
    let confirm = layout.confirm.unwrap();
    let confirm_local = (
        confirm.x + confirm.width as i32 / 2,
        confirm.y + confirm.height as i32 / 2,
    );
    let stop = layout.stop.unwrap();
    let stop_local = (
        stop.x + stop.width as i32 / 2,
        stop.y + stop.height as i32 / 2,
    );
    let root = |p: (i32, i32)| (b.x + p.0, b.y + p.1);

    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs = vec![
        UiInput::RootClick {
            source: InputSource::Physical,
            local: confirm_local,
            root: root(confirm_local),
            time: 199,
            predates: true,
        },
        UiInput::RootClick {
            source: InputSource::Physical,
            local: stop_local,
            root: root(stop_local),
            time: 199,
            predates: true,
        },
    ];
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
    assert!(events.next().now_or_never().is_none());
    assert!(hud.prior_stops.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn stationary_stop_click_after_dpi_redock_but_before_marker_still_stops() {
    let mut hud = live_on(1920, 96);
    hud.windows.dock.as_mut().unwrap().height = 1080;
    let mut events = hud.events.stream();
    hud.windows.server_time = Some(100);
    show(&mut hud, PillState::Running);
    let old_stop = hud.layout.as_ref().unwrap().stop.unwrap();
    let old_bounds = hud.layout.as_ref().unwrap().bounds;
    let stop_screen = (
        old_bounds.x + old_stop.x + old_stop.width as i32 / 2,
        old_bounds.y + old_stop.y + old_stop.height as i32 / 2,
    );

    hud.windows.dpi = Some(108);
    hud.windows.server_time = Some(200);
    hud.windows.inputs.push(UiInput::Redraw);
    hud.poll().unwrap();

    let new_bounds = hud.layout.as_ref().unwrap().bounds;
    let new_local = (stop_screen.0 - new_bounds.x, stop_screen.1 - new_bounds.y);
    assert!(
        hud.layout
            .as_ref()
            .unwrap()
            .stop
            .unwrap()
            .contains(new_local.0, new_local.1)
    );
    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local: new_local,
        root: stop_screen,
        time: 199,
        predates: true,
    });
    hud.poll().unwrap();
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::StopClicked
    );
}

#[test]
fn trusted_drag_tracks_dpi_without_scaling_screen_coordinates() {
    let mut hud = live_hud();
    hud.windows.dock = Some(Rect {
        width: 1024,
        ..SCREEN
    });
    let PillState::Reviewing(prompt) = review_state() else {
        unreachable!()
    };
    let context = HudContext {
        presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            prompt: prompt.clone(),
            preview: Some(ConfirmPreview::drag((-300, 220), (-120, 220))),
        }),
        ..Default::default()
    };
    let mut review = scene(PillState::Reviewing(prompt));
    review.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -220,
            y: 60,
            width: 40,
            height: 40,
        },
    });
    hud.request(Command::Present(review, Some(context)))
        .unwrap();
    for scale in [1, 2] {
        if scale == 2 {
            hud.windows.dpi = Some(192);
            hud.windows.inputs.push(UiInput::Redraw);
            hud.poll().unwrap();
        }
        let canvas = hud.windows.canvas.as_ref().unwrap();
        for (x, y) in [
            (100, 220),
            (200 - 14 * scale, 220 + 8 * scale),
            (200 + 21 * scale, 220),
        ] {
            assert_eq!(canvas.pixel(x, y).unwrap().red(), 217);
        }
        assert_eq!(canvas.pixel(100, 80).unwrap().alpha(), 0);
    }
    hud.shared.minimum_generation.store(1, Ordering::Release);
    hud.poll().unwrap();
    assert!(!has_marks(hud.windows.canvas.as_ref().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn agent_permission_requires_a_settled_physical_click_and_exclusive_ticket() {
    use crate::daemon::{AgentPermissionDecision, AgentPermissionRequest, JobRef};
    let (overlay, mut hud, rx) = queued_hud();
    hud.windows.dock = Some(Rect {
        width: 1600,
        ..SCREEN
    });
    hud.windows.dpi = Some(192);
    let mut events = overlay.events();
    let card = TrustedPresentation::AgentPermission {
        presentation_id: 91,
        uplink_name: "codex".into(),
        request: AgentPermissionRequest {
            job_ref: JobRef(uuid::Uuid::new_v4()),
            request_id: "request".into(),
            title: "Run tests".into(),
            allow_once: Some("run-1".into()),
            reject_once: Some("deny-1".into()),
        },
    };
    for fail in [true, false] {
        hud.windows.fail_draw = fail;
        let mut pending = overlay.present_trusted(
            scene(PillState::Running),
            HudContext::default(),
            card.clone(),
        );
        assert!(pending.as_mut().now_or_never().is_none());
        let (cmd, ack) = rx.try_recv().unwrap();
        ack(hud.request(cmd));
        if fail {
            assert!(matches!(pending.await, Err(OverlayError::Backend(_))));
            assert!(overlay.active_trusted().is_none() && !hud.windows.visible);
        } else {
            pending.await.unwrap();
        }
    }
    assert_eq!(overlay.active_trusted(), Some(card));
    for dry in [true, false] {
        assert!(exclusive_request(&overlay, dry).await.is_err());
    }
    let layout = hud.layout.as_ref().unwrap();
    let allow = layout.confirm.unwrap();
    let deny = layout.cancel.unwrap();
    assert_eq!(allow.height, 72);
    assert!(layout.editor.is_none());
    let stale = click(Some(allow));
    tokio::time::advance(LAYOUT_SETTLE).await;
    hud.windows.inputs.extend([
        stale,
        UiInput::Click(
            allow.x + 10,
            allow.y + 10,
            InputSource::Synthetic,
            Instant::now(),
        ),
        UiInput::Click(
            deny.x + 10,
            deny.y + 10,
            InputSource::Synthetic,
            Instant::now(),
        ),
    ]);
    hud.poll().unwrap();
    assert!(events.next().now_or_never().is_none());
    for (button, decision) in [
        (
            allow,
            AgentPermissionDecision::AllowOnce {
                option_id: "run-1".into(),
            },
        ),
        (
            deny,
            AgentPermissionDecision::RejectOnce {
                option_id: "deny-1".into(),
            },
        ),
    ] {
        hud.windows.inputs.push(click(Some(button)));
        hud.poll().unwrap();
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            OverlayEvent::AgentPermissionDecided {
                presentation_id: 91,
                decision
            }
        );
    }
    let mut dismiss = overlay.present(scene(PillState::Ready));
    assert!(dismiss.as_mut().now_or_never().is_none());
    let (cmd, ack) = rx.try_recv().unwrap();
    ack(hud.request(cmd));
    dismiss.await.unwrap();
    assert!(overlay.active_trusted().is_none());
    assert!(hud.layout.as_ref().unwrap().confirm.is_none());
    assert!(exclusive_request(&overlay, false).now_or_never().is_none());
}

#[test]
fn canvas_reset_forces_retained_reupload_even_with_equal_workspace() {
    let mut hud = Hud::new(TestSurfaces::default(), Events::default());
    let mut s = scene(PillState::Ready);
    s.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -300,
            y: 20,
            width: 80,
            height: 40,
        },
    });
    hud.present(s.clone(), true).unwrap();
    let initial_uploads = hud.windows.canvas_updates;
    assert_eq!(initial_uploads, 1);
    hud.present(s.clone(), false).unwrap();
    assert_eq!(hud.windows.canvas_updates, initial_uploads);
    hud.windows.canvas_reset = true;
    hud.present(s, false).unwrap();
    assert_eq!(hud.windows.canvas_updates, initial_uploads + 1);
}

#[test]
fn synthetic_click_does_not_open_companion_quick_panel() {
    let mut hud = Hud::with_options(
        TestSurfaces::default(),
        Events::default(),
        HudOptions {
            style: HudStyle::Companion,
            ..Default::default()
        },
        Shared::default(),
    );
    hud.present_context(scene(PillState::Ready), Some(HudContext::default()))
        .unwrap();
    assert!(hud.chrome.compact && !hud.chrome.open);
    let layout = hud.layout.as_ref().unwrap().clone();
    let box_rect = hud.chrome.input(&layout).unwrap();
    let local = (
        box_rect.x + box_rect.width as i32 / 2,
        box_rect.y + box_rect.height as i32 / 2,
    );
    let root = (layout.bounds.x + local.0, layout.bounds.y + local.1);

    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Synthetic,
        local,
        root,
        time: 100,
        predates: false,
    });
    hud.poll().unwrap();
    assert!(!hud.chrome.open);

    hud.windows.inputs.push(UiInput::RootClick {
        source: InputSource::Physical,
        local,
        root,
        time: 101,
        predates: false,
    });
    hud.poll().unwrap();
    assert!(hud.chrome.open);
}

#[tokio::test(start_paused = true)]
async fn listening_replay_preserves_ordinals_across_refresh_then_restores_guide() {
    use crate::telemetry::history::*;
    let mut hud = live_hud();
    let mut scene = scene(PillState::Listening);
    scene.shapes.push(OverlayShape::Box {
        bounds: Rect {
            x: -260,
            y: 330,
            width: 40,
            height: 40,
        },
    });
    let refresh = || Command::Present(scene.clone(), Some(HudContext::default()));
    hud.request(refresh()).unwrap();
    let step = HistoryStep {
        version: HistoryVersion::V1,
        action: HistoryAction::Click,
        descriptor: HistoryDescriptor::Point([0.2, 0.5].try_into().unwrap()),
        display_ref: 0,
        offset_ms: 0,
        disposition: HistoryDisposition::Planned,
        confirmed: false,
        dry_run: true,
    };
    let wait = HistoryStep {
        action: HistoryAction::Wait,
        descriptor: HistoryDescriptor::NonSpatial,
        ..step
    };
    for invalid in [
        wait,
        HistoryStep {
            display_ref: 5,
            ..step
        },
    ] {
        assert!(
            hud.request(Command::Replay(vec![invalid].try_into().unwrap()))
                .is_err()
        );
    }
    let next = HistoryStep {
        descriptor: HistoryDescriptor::Point([0.8, 0.5].try_into().unwrap()),
        ..step
    };
    hud.request(Command::Replay(vec![step, wait, next].try_into().unwrap()))
        .unwrap();
    let guide = |h: &Hud<TestSurfaces>| {
        h.windows
            .canvas
            .as_ref()
            .unwrap()
            .pixel(60, 350)
            .unwrap()
            .alpha()
            != 0
    };
    assert!(!guide(&hud));
    tokio::time::advance(Duration::from_millis(900)).await;
    hud.request(refresh()).unwrap();
    hud.request(Command::Locale(Locale::Es)).unwrap();
    tokio::time::advance(Duration::from_millis(450)).await;
    hud.poll().unwrap();
    let mut cues = Cues::default();
    assert!(
        hud.replay
            .as_ref()
            .unwrap()
            .paint(Instant::now(), &mut cues)
    );
    assert_eq!(cues.badges, vec![((-256, 240), 1), ((-65, 240), 3)]);
    assert!(!guide(&hud));
    tokio::time::advance(Duration::from_millis(250)).await;
    hud.poll().unwrap();
    assert!(hud.replay.is_none() && guide(&hud));
}

#[tokio::test(start_paused = true)]
async fn selected_output_docks_inside_its_own_work_area_and_replay_skips_monitor_gaps() {
    use crate::{desktop::MonitorInfo, telemetry::history::*};
    let mut h = live_hud();
    let left = Rect {
        x: -320,
        y: 0,
        width: 120,
        height: 480,
    };
    let right = Rect {
        x: -160,
        y: 0,
        width: 160,
        height: 480,
    };
    h.windows.monitors = vec![
        MonitorInfo {
            id: "primary".into(),
            primary: true,
            bounds: right,
            work_area: None,
            scale_factor: 1.0,
        },
        MonitorInfo {
            id: "left".into(),
            primary: false,
            bounds: left,
            work_area: Some(Rect {
                x: -360,
                y: 30,
                width: 230,
                height: 405,
            }),
            scale_factor: 1.5,
        },
    ];
    let control = HudOptions {
        monitor_id: Some("primary".into()),
        ..h.options.clone()
    };
    assert_eq!(control.clone().with_hud_monitor(None), control);
    h.options = control.clone().with_hud_monitor(Some("left".into()));
    show(&mut h, PillState::Listening);
    let layout = h.layout.as_ref().unwrap();
    assert_eq!(
        layout.host,
        Rect {
            y: 30,
            height: 405,
            ..left
        }
    );
    assert_eq!(layout.bounds.y, 48);
    assert_eq!(h.dock_id, "left");
    let pos = |x, y| {
        let p = NormPoint::from_pixel(SCREEN, x, y).unwrap();
        HistoryPoint::try_from([p.x, p.y]).unwrap()
    };
    let step = HistoryStep {
        version: HistoryVersion::V1,
        action: HistoryAction::Drag,
        descriptor: HistoryDescriptor::Vector {
            from: pos(-270, 220),
            to: pos(-40, 220),
        },
        display_ref: 1,
        offset_ms: 0,
        disposition: HistoryDisposition::Executed,
        confirmed: true,
        dry_run: false,
    };
    let point = HistoryStep {
        action: HistoryAction::Move,
        descriptor: HistoryDescriptor::Point([0.5, 0.5].try_into().unwrap()),
        display_ref: 0,
        ..step
    };
    h.request(Command::Replay(vec![step, point].try_into().unwrap()))
        .unwrap();
    tokio::time::advance(Duration::from_millis(500)).await;
    h.poll().unwrap();
    let image = h.windows.canvas.as_ref().unwrap();
    assert!(image.pixel(75, 220).unwrap().blue() > 100);
    assert!(image.pixel(220, 220).unwrap().blue() > 100);
    assert_eq!(image.pixel(140, 220).unwrap().alpha(), 0);
    tokio::time::advance(Duration::from_millis(300)).await;
    let mut cues = Cues::default();
    assert!(h.replay.as_ref().unwrap().paint(Instant::now(), &mut cues));
    assert_eq!(cues.badges, vec![((-40, 220), 1), ((-260, 240), 2)]);
    assert_eq!(cues.paths.len(), 1);
    h.windows.monitors.pop();
    h.windows.inputs.push(UiInput::Redraw);
    h.poll().unwrap();
    assert_eq!(h.dock_id, "primary");
    assert!(h.replay.is_none());
    assert_eq!(h.options.monitor_id.as_deref(), Some("left"));
    assert_eq!(control.monitor_id.as_deref(), Some("primary"));
}

fn long_review(
    height: u32,
    scale: f32,
    preview: Option<ConfirmPreview>,
) -> (PillState, PillLayout) {
    let host = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height,
    };
    let prompt = ReviewPrompt {
        review_id: 1,
        presentation_id: 2,
        deadline: Instant::now() + Duration::from_secs(30),
        details: Arc::new(ReviewDetails {
            action: ReviewAction::OpenUrl,
            target: Some("https://example.invalid/".into()),
            application: None,
            display: None,
            effect: Some((1..=60).map(|n| format!("Test line {n}\n")).collect()),
        }),
    };
    let review = Scene {
        bounds: host,
        ..scene(PillState::Reviewing(prompt.clone()))
    };
    let layout = PillLayout::live(
        &review,
        host,
        HudOptions {
            scale: Some(scale),
            top_offset: 0,
            locale: Locale::En,
            ..Default::default()
        },
        &HudPresentation::Trusted(TrustedPresentation::DesktopReview { prompt, preview }),
    );
    (review.pill, layout)
}

#[test]
fn tall_review_scrolls_by_whole_lines_through_the_confirmation_hint() {
    let (state, mut layout) = long_review(1020, 3., None);
    let scale = layout.scale;
    let line_h = (20. * scale).round() as u32;
    let card = layout.card.as_ref().unwrap();
    let vp = card.detail_viewport(scale);
    assert_eq!(layout.bounds.y, layout.host.y + 24);
    assert_eq!(layout.bounds.height, layout.host.height - 48);
    assert!(card.overflow > 0);
    assert_eq!(vp.height % line_h, 0);
    assert_eq!(vp.height + card.overflow, card.summary.height);
    assert!(
        card.detail
            .ends_with("Test line 60\nClick Confirm physically")
    );

    // Compare each visible pixel with the corresponding rows of an uncut card.
    let mut renderer = Renderer::new();
    let (_, uncut) = long_review(4096, scale, None);
    assert_eq!(uncut.bounds.y, uncut.host.y);
    assert_eq!(uncut.card.as_ref().unwrap().overflow, 0);
    let full = renderer.pill(&state, &uncut, "", None).unwrap();
    let crop = |p: &Pixmap, scroll: u32| {
        let rect = tiny_skia::IntRect::from_xywh(vp.x, vp.y + scroll as i32, vp.width, vp.height);
        p.clone_rect(rect.unwrap()).unwrap()
    };
    for scroll in (0..=card.overflow).step_by(line_h as usize) {
        let card = layout.card.as_mut().unwrap();
        if scroll > 0 {
            assert!(card.scroll_by(1, scale));
        }
        assert_eq!(card.scroll, scroll);
        let pill = renderer.pill(&state, &layout, "", None).unwrap();
        assert_eq!(crop(&pill, 0), crop(&full, scroll));
        let bottom = vp.y as u32 + vp.height;
        let background = pill.pixel(vp.x as u32, bottom);
        assert!((vp.x as u32..vp.x as u32 + vp.width).all(|x| pill.pixel(x, bottom) == background));
        if scroll == 0 {
            assert_ne!(pill.pixel(pill.width() - 24, vp.y as u32), background);
        }
    }
    let card = layout.card.as_mut().unwrap();
    assert_eq!(card.scroll, card.overflow);
    assert!(!card.scroll_by(1, scale));

    // A redraw on a new display retains the pixel offset from the previous DPI.
    card.scroll = 20;
    let resized = renderer.pill(&state, &layout, "", None).unwrap();
    assert_eq!(crop(&resized, 0), crop(&full, 0));

    layout.reserve_recording(&state);
    let card = layout.card.as_mut().unwrap();
    card.scroll_by(i32::MAX, scale);
    assert_eq!(card.scroll, card.overflow);
    assert_eq!(card.detail_viewport(scale).height, vp.height);
    assert_eq!(card.scroll + vp.height, card.summary.height);
    assert_eq!(card.scroll % line_h, 0);
}

#[test]
fn fractional_review_scale_rounds_each_line_and_gap_once() {
    // A multi-row wheel event must use the same rounded height as each text run.
    let (_, mut small) = long_review(243, 1.125, None);
    assert_eq!(small.bounds.height, 243);
    let card = small.card.as_mut().unwrap();
    assert_eq!(card.summary.height % 23, 0);
    assert!(card.scroll_by(2, small.scale));
    assert_eq!(card.scroll, 46);
    let (_, roomy) = long_review(1020, 1.25, None);
    assert_eq!(roomy.card.unwrap().overflow, 0);
}

#[test]
fn review_preview_flip_preserves_clearance() {
    let preview = ConfirmPreview::target(HudTarget {
        point: (960, 120),
        bounds: None,
    });
    let (_, capped) = long_review(1020, 3., Some(preview.clone()));
    assert_eq!(capped.bounds.y, 24);
    let (_, flipped) = long_review(4096, 3., Some(preview));
    assert_eq!(flipped.bounds.y + flipped.bounds.height as i32, 4096 - 24);
}

#[tokio::test(start_paused = true)]
async fn a_long_request_scrolls_without_moving_actions_or_the_uplink_name() {
    use crate::daemon::{AgentPermissionRequest, JobRef};
    let mut h = live_hud();
    let card = TrustedPresentation::AgentPermission {
        presentation_id: 1,
        uplink_name: "Studio".into(),
        request: AgentPermissionRequest {
            job_ref: JobRef(uuid::Uuid::new_v4()),
            request_id: "1".into(),
            title: format!("{}{}", "Check settings ".repeat(95), "Final line"),
            allow_once: Some("one".into()),
            reject_once: None,
        },
    };
    h.present_context(
        scene(PillState::Running),
        Some(HudContext {
            presentation: HudPresentation::Trusted(card),
            ..Default::default()
        }),
    )
    .unwrap();
    let before = h.pill.clone().unwrap();
    let l = h.layout.as_ref().unwrap();
    assert_eq!(l.card.as_ref().unwrap().title, "ACP Studio");
    assert_eq!(
        h.windows.permission_hit,
        Some((1, l.card.as_ref().unwrap().detail_viewport(l.scale)))
    );
    let controls = (l.stop, l.confirm, l.cancel);
    h.windows.inputs.push(UiInput::CardScroll(100));
    h.poll().unwrap();
    let after = h.pill.as_ref().unwrap();
    let l = h.layout.as_ref().unwrap();
    assert_eq!(controls, (l.stop, l.confirm, l.cancel));
    let rows = |p: &Pixmap, start: usize, end: usize| p.pixels()[start * 320..end * 320].to_vec();
    assert!(rows(&before, 0, 48) == rows(after, 0, 48));
    assert!(rows(&before, 60, 300) != rows(after, 60, 300));
    let bottom = before.height() as usize;
    assert!(rows(&before, bottom - 50, bottom) == rows(after, bottom - 50, bottom));
}
