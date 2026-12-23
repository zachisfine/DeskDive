use std::io::Write as _;

use futures::{FutureExt, StreamExt};

use super::*;

/// Built directly, so no capture helper or compositor is needed.
fn desktop() -> CaptureDriver {
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    CaptureDriver {
        core: Arc::default(),
        capture: Arc::new(Mutex::new(CaptureSession::Single {
            tool: CaptureTool::Grim,
            bounds,
        })),
    }
}

#[test]
fn gnome_sessions_use_the_portal_unless_nested_in_wlroots() {
    for current in ["GNOME", "ubuntu:GNOME", "GNOME-Classic"] {
        assert_eq!(
            CaptureTool::from_session(Some(current), None, Some("true")),
            CaptureTool::Portal
        );
        assert_eq!(
            CaptureTool::detect_from(Some(current), None, None, Some("nested"), None),
            CaptureTool::Grim
        );
    }
    assert_eq!(
        CaptureTool::from_session(None, Some("gnome"), None),
        CaptureTool::Portal
    );
}

#[test]
fn kde_sessions_use_kwin_and_wlroots_uses_grim() {
    use CaptureTool::{Grim, KWin};
    for (current, session, full) in [
        (Some("KDE"), None, None),
        (Some("KDE:GNOME"), None, None),
        (Some("KDE"), Some("gnome"), Some("false")),
        (Some("plasma"), None, None),
        (None, Some("plasma"), None),
        (
            None,
            Some("/usr/share/wayland-sessions/plasma.desktop"),
            None,
        ),
        (None, None, Some("true")),
    ] {
        assert_eq!(
            CaptureTool::from_session(current, session, full),
            KWin,
            "{current:?}/{session:?}/{full:?}"
        );
    }
    for (current, session, full) in [
        (Some("Hyprland"), None, None),
        (Some("sway"), None, None),
        (Some("sway"), Some("plasma"), Some("true")),
        (None, None, None),
    ] {
        assert_eq!(
            CaptureTool::from_session(current, session, full),
            Grim,
            "{current:?}/{session:?}/{full:?}"
        );
    }
}

#[test]
fn a_spectacle_scratch_directory_is_private_and_removed_on_drop() {
    let shot = TempShot::new().unwrap();
    let dir = shot.dir.clone();
    let config = shot.config.clone();
    let path = shot.path().to_owned();
    assert!(dir.is_dir());
    assert!(config.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    std::fs::write(&path, b"not really a png").unwrap();
    let command = spectacle_command(&shot);
    assert!(
        command
            .get_envs()
            .any(|(name, value)| name == "XDG_CONFIG_HOME" && value == Some(config.as_os_str()))
    );
    drop(shot);
    assert!(!path.exists());
    assert!(!config.exists());
    assert!(!dir.exists());
}

#[test]
fn grim_per_output_matches_overlay_monitor_coordinates() {
    let outputs = vec![
        LogicalOutput {
            name: "DP-1".into(),
            logical: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            native: (1920, 1080),
            scale: 1.0,
        },
        LogicalOutput {
            name: "DP-2".into(),
            logical: Rect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
            native: (3840, 2160),
            scale: 2.0,
        },
    ];
    let monitors = fallback_monitors_from_outputs(&outputs).unwrap();
    let overlay = overlay_monitors(&outputs).unwrap();
    assert_eq!(
        monitors.iter().map(|m| m.info.clone()).collect::<Vec<_>>(),
        overlay
    );
    assert_eq!(
        overlay[0].bounds,
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080
        }
    );
    assert_eq!(
        overlay[1].bounds,
        Rect {
            x: 3840,
            y: 0,
            width: 3840,
            height: 2160
        }
    );
    let union = monitor_union(&monitors).unwrap();
    let shot = capture_grim_with(
        &monitors,
        union,
        &mut |output| {
            Ok(match output.id.as_str() {
                "DP-1" => RgbaImage::from_pixel(1920, 1080, image::Rgba([10, 20, 30, 255])),
                "DP-2" => RgbaImage::from_pixel(3840, 2160, image::Rgba([40, 50, 60, 255])),
                _ => unreachable!(),
            })
        },
        &mut || unreachable!("per-output path should avoid full-desktop rescale"),
    )
    .unwrap();
    assert_eq!(shot.dimensions(), (7680, 2160));
    assert_eq!(shot.get_pixel(100, 100).0, [10, 20, 30, 255]);
    assert_eq!(shot.get_pixel(3840 + 100, 100).0, [40, 50, 60, 255]);
}

#[test]
fn a_failing_grim_explains_when_the_compositor_lacks_wlr_screencopy() {
    let status = std::process::Command::new("sh")
        .args(["-c", "exit 1"])
        .status()
        .unwrap();
    let error = grim_exit_error(
        &status,
        b"compositor doesn't support wlr-screencopy-unstable-v1\n",
    );
    let message = error.to_string();
    assert!(
        message.contains("wlr-screencopy") && message.contains("wlroots"),
        "{message}"
    );
}

fn kwin_results(pairs: &[(&str, Variant<'_>)]) -> HashMap<String, OwnedVariant> {
    pairs
        .iter()
        .map(|(key, value)| {
            (
                (*key).to_owned(),
                OwnedVariant::try_from(value.try_clone().unwrap()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn kwin_worker_reports_an_unavailable_bus_to_the_monitor_probe() {
    let worker =
        KWinWorker::start(zbus::connection::Builder::address("unix:path=/dev/null")).unwrap();
    assert!(matches!(
        worker.capture(vec!["DP-1".into()]),
        Err(DesktopError::Unavailable(e)) if e.contains("cannot connect to the session bus")
    ));
}

#[cfg(feature = "tray")] // zbus/service
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kwin_reuses_one_bus_connection_for_fresh_frames() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use zbus::connection::Builder;

    struct Screenshot(Arc<Mutex<Vec<String>>>);

    #[zbus::interface(name = "org.kde.KWin.ScreenShot2")]
    impl Screenshot {
        fn capture_screen(
            &self,
            screen: &str,
            options: HashMap<String, OwnedVariant>,
            fd: Fd<'_>,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> HashMap<String, OwnedVariant> {
            assert_eq!(screen, "DP-1");
            assert!(bool::try_from(&options["native-resolution"]).unwrap());
            assert!(!bool::try_from(&options["include-cursor"]).unwrap());
            let mut senders = self.0.lock().unwrap();
            senders.push(header.sender().unwrap().to_string());
            let n = senders.len() as u8;
            let mut socket = UnixStream::from(fd.as_fd().try_clone_to_owned().unwrap());
            socket.write_all(&[n, 20, 30, 255].repeat(4)).unwrap();
            kwin_results(&[
                ("format", Variant::from(17u32)),
                ("width", Variant::from(2u32)),
                ("height", Variant::from(2u32)),
                ("stride", Variant::from(8u32)),
                ("scale", Variant::from(if n == 4 { 1.5 } else { 2.0 })),
            ])
        }
    }

    let mut daemon = match tokio::process::Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        child => child.unwrap(),
    };
    let mut address = String::new();
    BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut address)
        .await
        .unwrap();
    let senders = Arc::new(Mutex::new(Vec::new()));
    let _service = Builder::address(address.trim())
        .serve_at(KWIN_PATH, Screenshot(senders.clone()))
        .name(KWIN_SERVICE)
        .build()
        .await
        .unwrap();
    let worker = KWinWorker::start(Builder::address(address.trim())).unwrap();
    let output = LogicalOutput {
        name: "DP-1".into(),
        logical: Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        native: (2, 2),
        scale: 2.0,
    };
    let monitors = init_kwin_monitors(&worker, &[output]).unwrap();
    let bounds = monitors[0].info.bounds;
    for n in 2..=3 {
        let image = capture_kwin_region(&worker, &monitors, bounds).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [n, 20, 30, 255]);
    }
    assert!(matches!(
        capture_kwin_region(&worker, &monitors, bounds),
        Err(DesktopError::Backend(e)) if e.contains("changed scale")
    ));
    drop(worker);
    daemon.kill().await.unwrap();
    let senders = senders.lock().unwrap();
    assert_eq!(*senders, vec![senders[0].clone(); 4]);
}

#[test]
fn kwin_meta_requires_a_valid_scale_and_reads_the_screen_reply() {
    let results = kwin_results(&[
        ("type", Variant::from("raw")),
        ("format", Variant::from(16u32)),
        ("width", Variant::from(1440u32)),
        ("height", Variant::from(2560u32)),
        ("stride", Variant::from(5760u32)),
        ("scale", Variant::from(1.2f64)),
    ]);
    let meta = KWinMeta::from_results(&results).unwrap();
    assert_eq!((meta.width, meta.height, meta.stride), (1440, 2560, 5760));
    assert!((meta.scale - 1.2).abs() < f64::EPSILON);

    let missing_scale = kwin_results(&[
        ("type", Variant::from("raw")),
        ("format", Variant::from(16u32)),
        ("width", Variant::from(1u32)),
        ("height", Variant::from(1u32)),
        ("stride", Variant::from(4u32)),
    ]);
    assert!(KWinMeta::from_results(&missing_scale).is_err());

    let bad_scale = kwin_results(&[
        ("type", Variant::from("raw")),
        ("format", Variant::from(16u32)),
        ("width", Variant::from(1u32)),
        ("height", Variant::from(1u32)),
        ("stride", Variant::from(4u32)),
        ("scale", Variant::from(0.0f64)),
    ]);
    assert!(KWinMeta::from_results(&bad_scale).is_err());

    let png = kwin_results(&[("type", Variant::from("png"))]);
    assert!(KWinMeta::from_results(&png).is_err());
}

#[test]
fn the_kwin_stream_reader_handles_split_writes_truncation_and_timeout() {
    let meta = KWinMeta {
        format: 16,
        width: 2,
        height: 1,
        stride: 8,
        scale: 1.0,
    };
    let (read, mut write) = UnixStream::pair().unwrap();
    let writer = std::thread::spawn(move || {
        write.write_all(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
    });
    let data = read_kwin_stream(read, &meta, Instant::now() + Duration::from_secs(2)).unwrap();
    writer.join().unwrap();
    assert_eq!(data, vec![1, 2, 3, 4, 5, 6, 7, 8]);

    let (read, mut write) = UnixStream::pair().unwrap();
    write.write_all(&[1, 2, 3]).unwrap();
    drop(write);
    let error = read_kwin_stream(read, &meta, Instant::now() + Duration::from_secs(2)).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("truncated"), "{message}");

    let (read, _write) = UnixStream::pair().unwrap();
    let started = Instant::now();
    let error =
        read_kwin_stream(read, &meta, Instant::now() + Duration::from_millis(150)).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2));
    let message = error.to_string();
    assert!(message.contains("did not answer"), "{message}");
}

#[test]
fn kwin_raw_frames_convert_common_qimage_formats_and_stride() {
    let pixel = |format: u32, bytes: [u8; 4]| -> RgbaImage {
        let meta = KWinMeta {
            format,
            width: 2,
            height: 1,
            stride: 12,
            scale: 1.0,
        };
        // Two pixels per row, with four bytes of row padding.
        let data = vec![
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[0], bytes[1], bytes[2], bytes[3], 0, 0,
            0, 0,
        ];
        decode_kwin_frame(meta, data).unwrap()
    };
    // Format 4 (RGB32): B,G,R,X -> R,G,B,255.
    assert_eq!(pixel(4, [1, 2, 3, 0])[(0, 0)], image::Rgba([3, 2, 1, 255]));
    // Format 5 (ARGB32): B,G,R,A -> R,G,B,A.
    assert_eq!(pixel(5, [1, 2, 3, 4])[(0, 0)], image::Rgba([3, 2, 1, 4]));
    // Format 6 (ARGB32_Premultiplied): B,G,R,A -> unpremultiplied RGBA.
    assert_eq!(
        pixel(6, [128, 64, 32, 255])[(0, 0)],
        image::Rgba([32, 64, 128, 255])
    );
    // Format 16 (RGBX8888): R,G,B,X -> R,G,B,255.
    assert_eq!(pixel(16, [1, 2, 3, 0])[(0, 0)], image::Rgba([1, 2, 3, 255]));
    // Format 17 (RGBA8888): already RGBA.
    assert_eq!(pixel(17, [1, 2, 3, 4])[(0, 0)], image::Rgba([1, 2, 3, 4]));
    // Format 18 (RGBA8888_Premultiplied): unpremultiplied in place.
    assert_eq!(
        pixel(18, [32, 64, 128, 255])[(0, 0)],
        image::Rgba([32, 64, 128, 255])
    );
    let meta = KWinMeta {
        format: 99,
        width: 1,
        height: 1,
        stride: 4,
        scale: 1.0,
    };
    assert!(decode_kwin_frame(meta, vec![0; 4]).is_err());
}

#[test]
fn kwin_raw_frames_skip_padding_rows_and_unpremultiply() {
    let meta = KWinMeta {
        format: 16,
        width: 2,
        height: 2,
        stride: 12,
        scale: 1.0,
    };
    let data = vec![
        10, 20, 30, 0, 40, 50, 60, 0, 99, 99, 99, 99, 70, 80, 90, 0, 11, 22, 33, 0, 88, 88, 88, 88,
    ];
    let image = decode_kwin_frame(meta, data).unwrap();
    assert_eq!(image[(0, 0)], image::Rgba([10, 20, 30, 255]));
    assert_eq!(image[(1, 0)], image::Rgba([40, 50, 60, 255]));
    assert_eq!(image[(0, 1)], image::Rgba([70, 80, 90, 255]));
    assert_eq!(image[(1, 1)], image::Rgba([11, 22, 33, 255]));

    // RGBA8888_Premultiplied with alpha 0, partial alpha, and an
    // out-of-range premultiplied channel that must clamp to 255.
    let meta = KWinMeta {
        format: 18,
        width: 3,
        height: 1,
        stride: 12,
        scale: 1.0,
    };
    let image =
        decode_kwin_frame(meta, vec![0, 0, 0, 0, 128, 64, 32, 128, 200, 200, 200, 100]).unwrap();
    assert_eq!(image[(0, 0)], image::Rgba([0, 0, 0, 0]));
    assert_eq!(image[(1, 0)], image::Rgba([255, 128, 64, 128]));
    assert_eq!(image[(2, 0)], image::Rgba([255, 255, 255, 100]));

    // ARGB32_Premultiplied: B,G,R,A bytes are swapped before un-premultiplying.
    let meta = KWinMeta {
        format: 6,
        width: 1,
        height: 1,
        stride: 4,
        scale: 1.0,
    };
    let image = decode_kwin_frame(meta, vec![128, 64, 32, 128]).unwrap();
    assert_eq!(image[(0, 0)], image::Rgba([64, 128, 255, 128]));
}

#[test]
fn an_observation_only_session_reports_no_input_events_instead_of_failing() {
    // The control owner ends the session on any error from this stream.
    assert!(desktop().input_events().next().now_or_never().is_none());
}

#[test]
fn a_command_that_never_answers_is_stopped_instead_of_waited_out() {
    let mut command = std::process::Command::new("sleep");
    command.arg("60");
    let started = Instant::now();
    let error = output_within(&mut command, Duration::from_millis(200)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// Children of this process that are dead but not yet waited for.
fn zombie_children() -> usize {
    let me = std::process::id().to_string();
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("stat")).ok())
        .filter(|stat| {
            // Format: "pid (name) state ppid ...". The name may contain
            // spaces, so split after its closing parenthesis.
            let mut rest = stat.rsplit_once(')').unwrap().1.split_whitespace();
            let (state, ppid) = (rest.next(), rest.next());
            state == Some("Z") && ppid == Some(me.as_str())
        })
        .count()
}

#[test]
fn a_timed_out_child_is_killed_and_reaped() {
    let mut command = std::process::Command::new("sleep");
    command.arg("61.375");
    let _ = output_within(&mut command, Duration::from_millis(200));
    // Other tests briefly leave zombies before they reap them. Only one
    // that never goes away is a leak.
    let deadline = Instant::now() + Duration::from_secs(3);
    while zombie_children() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(zombie_children(), 0, "the timed-out child must be reaped");
}

#[test]
fn a_finished_command_returns_all_of_its_output() {
    // Larger than a pipe buffer (64 KiB), so undrained pipes would deadlock.
    let mut command = std::process::Command::new("sh");
    command.args(["-c", "head -c 300000 /dev/zero; echo oops >&2; exit 3"]);
    let output = output_within(&mut command, Duration::from_secs(10)).unwrap();
    assert_eq!(output.stdout.len(), 300_000);
    assert_eq!(output.stderr, b"oops\n");
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn a_missing_command_is_reported_as_not_found() {
    let mut command = std::process::Command::new("deskdive-no-such-tool");
    let error = output_within(&mut command, Duration::from_secs(1)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn native_monitors_keep_their_pixels_and_never_overlap() {
    let logical = |x, y, width, height| Rect {
        x,
        y,
        width,
        height,
    };
    let monitors = place_monitors(vec![
        LogicalOutput {
            name: "left".into(),
            logical: logical(0, 0, 3840, 1600),
            native: (3840, 1600),
            scale: 1.0,
        },
        LogicalOutput {
            name: "right".into(),
            logical: logical(3840, 0, 1200, 2133),
            native: (1440, 2560),
            scale: 1.2,
        },
        LogicalOutput {
            name: "bottom".into(),
            logical: logical(1434, 1600, 1600, 900),
            native: (1600, 900),
            scale: 1.0,
        },
    ])
    .unwrap();
    let find = |id: &str| monitors.iter().find(|m| m.info.id == id).unwrap();
    let left = find("left");
    let right = find("right");
    let bottom = find("bottom");
    assert_eq!(left.info.bounds, logical(0, 0, 3840, 1600));
    assert_eq!(right.info.bounds, logical(4608, 0, 1440, 2560));
    assert_eq!(bottom.info.bounds, logical(1721, 1920, 1600, 900));
    assert_eq!(right.info.scale_factor, 1.2);
    assert!(left.info.primary && !right.info.primary);
    for (i, a) in monitors.iter().enumerate() {
        for b in &monitors[i + 1..] {
            assert!(
                !overlaps(a.info.bounds, b.info.bounds),
                "{} overlaps {}",
                a.info.id,
                b.info.id
            );
        }
    }
    assert_eq!(monitor_union(&monitors).unwrap(), logical(0, 0, 6048, 2820));
    assert_eq!(logical_union(&monitors).unwrap(), logical(0, 0, 5040, 2500));
}

#[test]
fn fractional_scaled_neighbours_do_not_overlap_by_a_pixel() {
    let monitors = place_monitors(vec![
        LogicalOutput {
            name: "left".into(),
            logical: Rect {
                x: 0,
                y: 0,
                width: 1371,
                height: 771,
            },
            native: (1920, 1080),
            scale: 1.4,
        },
        LogicalOutput {
            name: "right".into(),
            logical: Rect {
                x: 1371,
                y: 0,
                width: 1371,
                height: 771,
            },
            native: (1920, 1080),
            scale: 1.4,
        },
    ])
    .unwrap();
    assert_eq!(monitors[0].info.bounds.width, 1920);
    assert!(monitors[1].info.bounds.x >= 1920, "{monitors:?}");
    assert!(!overlaps(monitors[0].info.bounds, monitors[1].info.bounds));
}

#[test]
fn spectacle_capture_is_remapped_onto_the_native_monitor_grid() {
    let monitors = place_monitors(vec![
        LogicalOutput {
            name: "left".into(),
            logical: Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 2,
            },
            native: (4, 2),
            scale: 1.0,
        },
        LogicalOutput {
            name: "right".into(),
            logical: Rect {
                x: 4,
                y: 0,
                width: 2,
                height: 2,
            },
            native: (3, 3),
            scale: 1.5,
        },
    ])
    .unwrap();
    let mut spectacled = RgbaImage::from_pixel(12, 4, image::Rgba([200, 200, 200, 255]));
    for y in 0..4 {
        for x in 0..12 {
            let color = if x < 8 {
                [10, 20, 30, 255]
            } else {
                [40, 50, 60, 255]
            };
            spectacled.put_pixel(x, y, image::Rgba(color));
        }
    }
    let bounds = monitor_union(&monitors).unwrap();
    let mapped = map_spectacle_frame(&spectacled, &monitors, bounds).unwrap();
    assert_eq!(mapped.dimensions(), (9, 3));
    assert_eq!(mapped.get_pixel(0, 0), &image::Rgba([10, 20, 30, 255]));
    assert_eq!(mapped.get_pixel(3, 1), &image::Rgba([10, 20, 30, 255]));
    assert_eq!(mapped.get_pixel(4, 0), &image::Rgba([0, 0, 0, 255]));
    assert_eq!(mapped.get_pixel(0, 2), &image::Rgba([0, 0, 0, 255]));
    assert_eq!(mapped.get_pixel(6, 0), &image::Rgba([40, 50, 60, 255]));
    assert_eq!(mapped.get_pixel(8, 2), &image::Rgba([40, 50, 60, 255]));
}

#[test]
fn fractional_desktop_crop_does_not_borrow_a_neighbours_pixel() {
    // A uniform 1.5x screenshot divides at 0, 2, 3 and 6. The middle
    // output has two native pixels but only one source pixel per row.
    let monitors = place_monitors(
        [(-1, 1, 2), (0, 1, 2), (1, 2, 3)]
            .into_iter()
            .map(|(x, width, pixels)| LogicalOutput {
                name: format!("output-{x}"),
                logical: Rect {
                    x,
                    y: 0,
                    width,
                    height: 2,
                },
                native: (pixels, 3),
                scale: 1.5,
            })
            .collect(),
    )
    .unwrap();
    let shot = RgbaImage::from_fn(6, 3, |x, _| image::Rgba([x as u8, 0, 0, 255]));
    let middle = map_spectacle_frame(&shot, &monitors, monitors[1].info.bounds).unwrap();
    assert_eq!(middle.dimensions(), (2, 3));
    assert!(middle.pixels().all(|pixel| pixel[0] == 2));
}

#[test]
fn composing_monitors_fills_gaps_black_and_places_each_native_image() {
    let monitors = place_monitors(vec![
        LogicalOutput {
            name: "left".into(),
            logical: Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 2,
            },
            native: (4, 2),
            scale: 1.0,
        },
        LogicalOutput {
            name: "right".into(),
            logical: Rect {
                x: 4,
                y: 0,
                width: 2,
                height: 2,
            },
            native: (3, 3),
            scale: 1.5,
        },
    ])
    .unwrap();
    let left = RgbaImage::from_pixel(4, 2, image::Rgba([10, 20, 30, 255]));
    let right = RgbaImage::from_pixel(3, 3, image::Rgba([40, 50, 60, 255]));
    assert_eq!(monitors[0].info.bounds.width, 4);
    assert_eq!(monitors[1].info.bounds.x, 6);
    let mut canvas = blank_canvas(Rect {
        x: 0,
        y: 0,
        width: 9,
        height: 3,
    })
    .unwrap();
    copy_monitor(
        &mut canvas,
        Rect {
            x: 0,
            y: 0,
            width: 9,
            height: 3,
        },
        &left,
        monitors[0].info.bounds,
    );
    copy_monitor(
        &mut canvas,
        Rect {
            x: 0,
            y: 0,
            width: 9,
            height: 3,
        },
        &right,
        monitors[1].info.bounds,
    );
    assert_eq!(canvas.get_pixel(0, 0), &image::Rgba([10, 20, 30, 255]));
    assert_eq!(canvas.get_pixel(4, 0), &image::Rgba([0, 0, 0, 255]));
    assert_eq!(canvas.get_pixel(6, 0), &image::Rgba([40, 50, 60, 255]));
    assert_eq!(canvas.get_pixel(8, 2), &image::Rgba([40, 50, 60, 255]));
}

#[test]
fn spectacle_rejects_invalid_bounds_before_spawning_a_capture() {
    let monitors = vec![WaylandMonitor {
        info: MonitorInfo {
            id: "wayland".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        },
        logical: Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        },
    }];
    let invalid = capture_spectacle_region(
        &monitors,
        Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 4,
        },
    )
    .unwrap_err();
    assert!(matches!(invalid, DesktopError::InvalidInput(_)));
    let outside = capture_spectacle_region(
        &monitors,
        Rect {
            x: 10,
            y: 10,
            width: 4,
            height: 4,
        },
    )
    .unwrap_err();
    assert!(matches!(outside, DesktopError::Backend(_)));
}

#[test]
fn nested_compositor_markers_take_priority_over_inherited_kde_vars() {
    use CaptureTool::{Grim, KWin};
    assert_eq!(
        CaptureTool::detect_from(
            Some("KDE"),
            Some("plasma"),
            Some("true"),
            Some("hyprland-token"),
            None,
        ),
        Grim
    );
    assert_eq!(
        CaptureTool::detect_from(
            Some("KDE"),
            Some("plasma"),
            Some("true"),
            None,
            Some("/run/user/1000/sway.sock"),
        ),
        Grim
    );
    assert_eq!(
        CaptureTool::detect_from(Some("KDE"), None, None, None, Some(" ")),
        KWin
    );
}

#[test]
fn kwin_dbus_errors_distinguish_availability_from_screen_errors() {
    use zbus::fdo::Error as Fdo;
    let unavailable = [
        Fdo::ServiceUnknown("no service".into()),
        Fdo::NameHasNoOwner("no owner".into()),
        Fdo::NoReply("no reply".into()),
        Fdo::Timeout("timeout".into()),
        Fdo::TimedOut("timed out".into()),
        Fdo::Disconnected("disconnected".into()),
        Fdo::NoServer("no server".into()),
        Fdo::IOError("io".into()),
        Fdo::UnknownObject("unknown object".into()),
        Fdo::UnknownInterface("unknown interface".into()),
        Fdo::UnknownMethod("unknown method".into()),
        Fdo::AccessDenied("access denied".into()),
    ];
    for error in unavailable {
        let outcome = kwin_call_error(zbus::Error::FDO(Box::new(error)));
        assert!(
            matches!(outcome, KWinCallError::Failed(DesktopError::Unavailable(_))),
            "{outcome:?}"
        );
    }
    for name in [
        "org.kde.KWin.ScreenShot2.Error.InvalidScreen",
        "org.kde.KWin.ScreenShot2.Error.InvalidArgument",
        "org.kde.KWin.ScreenShot2.Error.Cancelled",
        "org.kde.KWin.ScreenShot2.Error.NoAuthorized",
    ] {
        assert!(
            !kwin_dbus_unavailable_name(name),
            "{name} must not be classified as service unavailability"
        );
    }
    for name in [
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.NameHasNoOwner",
        "org.freedesktop.DBus.Error.UnknownObject",
        "org.freedesktop.DBus.Error.UnknownInterface",
        "org.freedesktop.DBus.Error.UnknownMethod",
        "org.freedesktop.DBus.Error.AccessDenied",
    ] {
        assert!(kwin_dbus_unavailable_name(name), "{name}");
    }
    let io = kwin_call_error(zbus::Error::InputOutput(std::sync::Arc::new(
        std::io::Error::other("bus io"),
    )));
    assert!(
        matches!(io, KWinCallError::Failed(DesktopError::Unavailable(_))),
        "{io:?}"
    );
    let invalid_args = kwin_call_error(zbus::Error::FDO(Box::new(Fdo::InvalidArgs(
        "bad screen".into(),
    ))));
    assert!(
        matches!(
            invalid_args,
            KWinCallError::Failed(DesktopError::Backend(_))
        ),
        "{invalid_args:?}"
    );
    let protocol = kwin_call_error(zbus::Error::IncorrectType);
    assert!(
        matches!(protocol, KWinCallError::Failed(DesktopError::Backend(_))),
        "{protocol:?}"
    );
}
#[test]
fn only_availability_failures_trigger_runtime_fallback() {
    assert!(kwin_error_is_unavailable(&DesktopError::Unavailable(
        "KWin unavailable".into()
    )));
    for error in [
        DesktopError::Backend("geometry changed".into()),
        DesktopError::InvalidInput("bounds".into()),
        DesktopError::StaleObservation(1),
        DesktopError::Cancelled,
    ] {
        assert!(!kwin_error_is_unavailable(&error), "{error:?}");
    }
    let empty = Rect {
        x: 0,
        y: 0,
        width: 0,
        height: 1,
    };
    assert!(sum_rects(std::iter::once(&empty), "test").is_err());
}

fn lazy_portal() -> WaylandDesktop {
    WaylandDesktop {
        tool: CaptureTool::Portal,
        monitor: true,
        wayland_input: true,
        restore_token: true,
        driver: Arc::default(),
    }
}

#[tokio::test]
async fn only_capture_is_claimed() {
    let driver = desktop();
    let portal = lazy_portal();
    let expected = Capabilities {
        capture: true,
        ..Default::default()
    };
    assert_eq!(driver.caps(), expected);
    assert_eq!(portal.capabilities(), expected);
    assert!(!driver.supports_bounded_hold());
    assert!(!portal.supports_hold());
    let press = Primitive::Press {
        button: MouseButton::Left,
    };
    let pacing = crate::control::ActionPacing::Calm;
    assert!(matches!(
        portal
            .apply_paced(1, press, pacing, CancellationToken::new())
            .await,
        Err(DesktopError::Unavailable(_))
    ));
}

#[test]
fn app_coverage_skips_empty_lists_and_never_opens_the_portal() {
    let portal = lazy_portal();
    let driver = desktop();
    let source = driver.monitors().unwrap()[0].bounds;
    let apps = ["private".into()];
    for backend in [&portal as &dyn DesktopBackend, &driver] {
        assert_eq!(backend.app_coverage(source, &[]), AppCoverage::Covered);
        assert_eq!(backend.app_coverage(source, &apps), AppCoverage::Uncertain);
        assert_eq!(
            backend.check_app_exclusion(source, &apps),
            CheckResult::Unavailable
        );
    }
    portal.configure_exclusions(&[]).unwrap();
    assert!(matches!(
        portal.configure_exclusions(&apps),
        Err(DesktopError::Unavailable(_))
    ));
    assert!(portal.driver.get().is_none());
}

#[test]
fn stage_three_and_four_require_independent_compositor_proofs() {
    let mut proof = WaylandEvidence {
        live_takeover: Some(InterventionCapability {
            source: InterventionSource::Evdev,
            relinquishment_bound: Duration::from_millis(100),
        }),
        compositor_authorized: true,
        pointer_verified: true,
        ..Default::default()
    };
    assert!(!proof.capabilities(true).input_injection);
    proof.release_verified = true;
    assert!(!proof.capabilities(false).input_injection);
    assert!(proof.capabilities(true).input_injection);
    assert!(!proof.capabilities(true).capture_exclusion);
    assert!(!proof.supports_hold(true));
    assert!(!proof.supports_confirmation(true));

    proof.trusted_presentation = true;
    proof.focus_and_hit_ownership = true;
    proof.clean_exclusion = true;
    assert!(!proof.supports_confirmation(true));
    proof.physical_approval = true;
    assert!(proof.supports_confirmation(true));
    assert!(!proof.supports_confirmation(false));
    proof.clean_exclusion = false;
    assert!(!proof.supports_confirmation(true));
    proof.clean_exclusion = true;
    proof.live_takeover = None;
    assert!(!proof.capabilities(true).input_injection);
    assert!(!proof.supports_confirmation(true));
}
