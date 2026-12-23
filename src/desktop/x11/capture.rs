mod composite;

use std::{fs::File, os::unix::fs::FileExt};

use x11rb::{
    image::{Image, PixelLayout},
    protocol::{
        shm::{self, ConnectionExt as _},
        xproto::{Drawable, ImageFormat, ImageOrder, Visualtype},
    },
};

use super::*;

struct Segment {
    id: shm::Seg,
    file: File,
    bytes: u32,
}

impl Segment {
    // MIT-SHM 1.2 gives us an owned fd. Reading it at offset zero after the
    // GetImage reply avoids unsafe mappings and SysV segments left on crashes.
    fn create(conn: &RustConnection, bytes: u32) -> XResult<Self> {
        let id = conn.generate_id()?;
        let reply = conn.shm_create_segment(id, bytes, false)?.reply()?;
        Ok(Self {
            id,
            file: File::from(reply.shm_fd),
            bytes,
        })
    }

    fn read(&self, conn: &RustConnection, drawable: Drawable, b: Rect) -> XResult<Vec<u8>> {
        let reply = conn
            .shm_get_image(
                drawable,
                b.x.try_into()?,
                b.y.try_into()?,
                b.width.try_into()?,
                b.height.try_into()?,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                self.id,
                0,
            )?
            .reply()?;
        if reply.size > self.bytes {
            return Err("ShmGetImage.size".into());
        }
        let mut data = vec![0; reply.size as usize];
        self.file.read_exact_at(&mut data, 0)?;
        Ok(data)
    }
}

impl X11Desktop {
    /// Alpha is normally opaque even when XWayland has masked the root.
    pub fn blank_capture_diagnostic(
        frame: &RgbaImage,
        gnome_wayland: bool,
    ) -> Option<&'static str> {
        (gnome_wayland && frame.pixels().all(|p| p[0] | p[1] | p[2] == 0)).then_some(
            "GNOME XWayland returned a blank desktop. For capture only, use a Wayland-enabled build with --session wayland and approve monitor sharing in the GNOME portal (xdg-desktop-portal-gnome, gst-launch-1.0 and the PipeWire plugin). Stock GNOME lacks zwlr_layer_shell_v1 for a visible HUD. Follow guidance in the terminal or sign in to GNOME on Xorg with --session x11 for desktop control."
        )
    }
}

fn gnome_wayland() -> bool {
    let env = |key| std::env::var(key).unwrap_or_default().to_ascii_lowercase();
    let session = env("XDG_SESSION_TYPE");
    (session == "wayland" || (session.is_empty() && !env("WAYLAND_DISPLAY").is_empty()))
        && [
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_DESKTOP",
            "DESKTOP_SESSION",
        ]
        .into_iter()
        .any(|key| {
            let name = env(key);
            name.contains("gnome") || name == "ubuntu"
        })
}

pub(super) struct Capture {
    gnome_wayland: bool,
    key: ScreenKey,
    composite: Option<composite::CompositeCapture>,
    readback: Readback,
}

struct Readback {
    segment: Option<Segment>,
    visual: Visualtype,
    format: xproto::Format,
}

impl Capture {
    pub(super) fn new(conn: &RustConnection, screen: usize) -> XResult<Self> {
        let s = &conn.setup().roots[screen];
        let visual = *s
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == s.root_visual)
            .ok_or("root_visual")?;
        PixelLayout::from_visual_type(visual)?;
        let format = *conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|f| f.depth == s.root_depth)
            .ok_or("root_depth")?;
        let segment = (|| -> XResult<_> {
            let version = conn.shm_query_version()?.reply()?;
            if (version.major_version, version.minor_version) < (1, 2) {
                return Err("MIT-SHM 1.2".into());
            }
            Segment::create(
                conn,
                u32::from(s.width_in_pixels)
                    .checked_mul(u32::from(s.height_in_pixels) * 4)
                    .ok_or("SHM size")?,
            )
        })()
        .ok();
        let gnome_wayland = gnome_wayland();
        if gnome_wayland {
            tracing::warn!(
                "GNOME may mask XWayland screenshots. Use --session wayland with the ScreenCast portal for capture only and follow guidance in the terminal. Stock GNOME lacks zwlr_layer_shell_v1 for a visible HUD. Sign in on Xorg for desktop control."
            );
        }
        Ok(Self {
            gnome_wayland,
            key: ScreenKey::new(screen, s.root),
            composite: composite::CompositeCapture::new(conn, screen).ok(),
            readback: Readback {
                segment,
                visual,
                format,
            },
        })
    }

    pub(super) fn uses_shm(&self) -> bool {
        self.readback.segment.is_some()
    }

    pub(super) fn grab(&mut self, conn: &Arc<RustConnection>, b: Rect) -> XResult<RgbaImage> {
        let frame = self.grab_frame(conn, b)?;
        if let Some(hint) = X11Desktop::blank_capture_diagnostic(&frame, self.gnome_wayland) {
            return Err(hint.into());
        }
        Ok(frame)
    }

    fn check_foreign_huds(&self, conn: &RustConnection, huds: &HudSnapshot) -> XResult<()> {
        // Pipeline property requests. Only tagged windows need a map-state
        // round trip, and a window destroyed since QueryTree can be ignored.
        let children = conn.query_tree(self.key.root)?.reply()?.children;
        // Headless readers must not create HUD atoms. Another process can
        // introduce them at any time after this connection was opened.
        let pill = conn.intern_atom(true, PILL_ATOM)?;
        let canvas = conn.intern_atom(true, CANVAS_ATOM)?;
        let panel = conn.intern_atom(true, PANEL_ATOM)?;
        let mut properties = Vec::new();
        for window in children {
            if !huds
                .windows
                .iter()
                .any(|h| h.surfaces().any(|id| id == window))
            {
                properties.push((window, conn.list_properties(window)?));
            }
        }
        let atoms = [
            pill.reply()?.atom,
            canvas.reply()?.atom,
            panel.reply()?.atom,
        ];
        for (window, cookie) in properties {
            if let Some(props) = skip_missing_window(cookie.reply())?
                && props.atoms.iter().any(|atom| atoms.contains(atom))
                && let Some(attrs) =
                    skip_missing_window(conn.get_window_attributes(window)?.reply())?
                && attrs.map_state == xproto::MapState::VIEWABLE
            {
                return Err(DesktopError::Unavailable(
                    "Another DeskDive HUD is visible on X11".into(),
                )
                .into());
            }
        }
        Ok(())
    }

    fn grab_frame(&mut self, conn: &Arc<RustConnection>, b: Rect) -> XResult<RgbaImage> {
        // A worker can start, map or close during a readback. Retry with the
        // new set of surfaces, never publish a frame spanning the handover.
        for _ in 0..3 {
            let huds = self.key.huds();
            self.check_foreign_huds(conn, &huds)?;
            // During handover one owner's hide cannot cover the other
            // owner's windows, even on a display without a compositor.
            let guarded = huds
                .windows
                .iter()
                .any(|h| h.visible && (h.composited || huds.windows.len() > 1));
            let image = if guarded {
                match &mut self.composite {
                    Some(c) => c.capture(conn, &mut self.readback, &huds.windows, b),
                    None => Err("XComposite unavailable".into()),
                }
            } else {
                // Plain X11 Work pairs its own hide. Standalone observations
                // on uncomposited displays retain the raw screenshot contract.
                self.readback.read_drawable(conn, self.key.root, b)
            };
            if !huds.matches(&self.key.huds()) {
                continue;
            }
            if !guarded || image.is_ok() {
                return image;
            }
            tracing::debug!("X11 capture requires physical hide");
            if let Some(image) = self.grab_hidden(conn, b, &huds)? {
                return Ok(image);
            }
        }
        Err("HUD kept changing during capture".into())
    }

    fn grab_hidden(
        &mut self,
        conn: &RustConnection,
        b: Rect,
        huds: &HudSnapshot,
    ) -> XResult<Option<RgbaImage>> {
        // Each hook waits for unmap, sync and compositor settling. Restore
        // every worker even when a later hook or the root readback fails.
        // The outermost physical hide owns stacking, including any HUD that
        // was already hidden by Work before this readback began.
        let mut restore = Vec::new();
        let mut result = (|| -> XResult<_> {
            for hud in huds.windows.iter().filter(|h| h.visible) {
                restore.push(&hud.hook);
                (hud.hook)(true)?;
            }
            let hidden = self.key.huds();
            if hidden.windows.iter().any(|h| h.visible) {
                return Ok(None);
            }
            self.check_foreign_huds(conn, &hidden)?;
            let image = self.readback.read_drawable(conn, self.key.root, b)?;
            Ok(hidden.matches(&self.key.huds()).then_some(image))
        })();
        // A later worker may have failed before joining the unmap stack.
        // Remap it first so the outer owner restores server order last.
        for hook in restore.into_iter().rev() {
            if let Err(error) = hook(false) {
                result = Err(error.into());
            }
        }
        // A retired worker's weak hook can fail before it acknowledges hide.
        // Our own hide/restore changes epochs, but never membership.
        if !huds.same_registrations(&self.key.huds()) {
            return Ok(None);
        }
        result
    }
}

impl Readback {
    /// SHM failure retries the very same drawable, including named and
    /// reconstructed pixmaps. Only the capture strategy may select the root.
    fn read_drawable(
        &mut self,
        conn: &RustConnection,
        drawable: Drawable,
        b: Rect,
    ) -> XResult<RgbaImage> {
        let width = b.width.try_into()?;
        let height = b.height.try_into()?;
        let mut data = if let Some(seg) = &self.segment
            && let Ok(data) = seg.read(conn, drawable, b)
        {
            data
        } else {
            if let Some(seg) = self.segment.take() {
                conn.shm_detach(seg.id)?.ignore_error();
            }
            conn.get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                b.x.try_into()?,
                b.y.try_into()?,
                width,
                height,
                !0,
            )?
            .reply()?
            .data
        };
        let order = conn.setup().image_byte_order;
        if self.format.bits_per_pixel == 32
            && order == ImageOrder::LSB_FIRST
            && (
                self.visual.red_mask,
                self.visual.green_mask,
                self.visual.blue_mask,
            ) == (0xff0000, 0xff00, 0xff)
        {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            return RgbaImage::from_raw(b.width, b.height, data)
                .ok_or_else(|| "GetImage.data".into());
        }

        // 16-bit roots, deep color and non-native byte order use the setup's
        // actual scanline padding and visual masks.
        let image = Image::new(
            width,
            height,
            self.format.scanline_pad.try_into()?,
            self.format.depth,
            self.format.bits_per_pixel.try_into()?,
            order.try_into()?,
            data.into(),
        )?;
        let layout = PixelLayout::from_visual_type(self.visual)?;
        Ok(RgbaImage::from_fn(b.width, b.height, |x, y| {
            let (r, g, b) = layout.decode(image.get_pixel(x as u16, y as u16));
            image::Rgba([(r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8, 255])
        }))
    }
}
