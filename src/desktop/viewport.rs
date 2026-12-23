use serde::{Deserialize, Serialize};

use super::{
    DesktopError, NormPoint, ObservationRef, ObservationStamp, Rect, index::clean_delivery,
};
use crate::{
    control::RefusalCode,
    decimal,
    models::{FrameDelivery, FrameRecipient},
};

pub const MAX_VIEW_REGIONS: usize = 16;

/// One half-open tile in the source raster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewRegion {
    pub id: String,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub source_width: u32,
    pub source_height: u32,
}

/// Issued and looked up only within the receiving client's scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ViewId(#[serde(with = "decimal")] pub u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinateSpace {
    #[default]
    SourceNormalized,
    ViewNormalized(ViewId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationViewport {
    pub view_id: ViewId,
    pub source: ObservationRef,
    pub source_bounds: Rect,
    pub source_raster: (u32, u32),
    /// Half-open coverage in source raster pixels, before delivery scaling.
    pub crop: Rect,
    pub delivered_raster: (u32, u32),
    #[serde(with = "decimal")]
    pub topology_revision: u64,
    #[serde(with = "decimal")]
    pub layout_revision: u64,
    #[serde(default)]
    pub regions: Vec<ViewRegion>,
}

fn raster((width, height): (u32, u32)) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width,
        height,
    }
}

pub(super) fn validate_source(bounds: Rect, size: (u32, u32)) -> Result<(), DesktopError> {
    // Use the same signed endpoint checks as native coordinate conversion.
    NormPoint::from_pixel(bounds, bounds.x, bounds.y)?;
    NormPoint::from_pixel(raster(size), 0, 0)?;
    Ok(())
}

fn contains_rect(outer: Rect, inner: Rect) -> bool {
    outer.contains(inner.x, inner.y)
        && inner.width > 0
        && inner.height > 0
        && inner.width <= outer.width - inner.x.abs_diff(outer.x)
        && inner.height <= outer.height - inner.y.abs_diff(outer.y)
}

/// Pixel centers use inclusive endpoints. Keep the ratio integral until
/// rounding so exact half-pixels cannot slip below a tie in normalization.
fn project((x, y): (i32, i32), from: Rect, to: Rect) -> Result<(i32, i32), DesktopError> {
    if !from.contains(x, y) {
        return Err(DesktopError::InvalidInput(format!("pixel ({x}, {y})")));
    }
    let axis = |offset: u32, extent: u32, origin: i32, pixels: u32| {
        let span = u64::from((extent - 1).max(1));
        let scaled = (u64::from(offset) * u64::from(pixels - 1) + span / 2) / span;
        (i64::from(origin) + scaled as i64) as i32
    };
    Ok((
        axis(x.abs_diff(from.x), from.width, to.x, to.width),
        axis(y.abs_diff(from.y), from.height, to.y, to.height),
    ))
}

/// Coverage uses half-open edges, including partial pixels at both ends.
fn coverage(roi: Rect, from: Rect, to: Rect) -> Result<Rect, DesktopError> {
    if !contains_rect(from, roi) {
        return Err(DesktopError::InvalidInput("crop outside source".into()));
    }
    let axis = |offset: u32, extent: u32, size: u32, pixels: u32| {
        let edge = |n| u64::from(n) * u64::from(pixels);
        let first = edge(offset) / u64::from(size);
        let end = edge(offset + extent).div_ceil(u64::from(size));
        (first as i32, (end - first) as u32)
    };
    let (x, width) = axis(roi.x.abs_diff(from.x), roi.width, from.width, to.width);
    let (y, height) = axis(roi.y.abs_diff(from.y), roi.height, from.height, to.height);
    Ok(Rect {
        x: to.x + x,
        y: to.y + y,
        width,
        height,
    })
}

impl ViewRegion {
    fn rect(&self) -> Option<Rect> {
        Some(Rect {
            x: self.x.try_into().ok()?,
            y: self.y.try_into().ok()?,
            width: self.w,
            height: self.h,
        })
    }

    pub fn validate_layout(regions: &[Self], size: (u32, u32)) -> Result<(), DesktopError> {
        if regions.len() > MAX_VIEW_REGIONS {
            return Err(DesktopError::InvalidInput("too many view regions".into()));
        }
        let bounds = raster(size);
        NormPoint::from_pixel(bounds, 0, 0)?;
        for (i, r) in regions.iter().enumerate() {
            if r.id.trim().is_empty()
                || !r.rect().is_some_and(|rect| contains_rect(bounds, rect))
                || r.source_width == 0
                || r.source_height == 0
                || regions[..i].iter().any(|other| {
                    r.id == other.id
                        || (r.x < other.x + other.w
                            && other.x < r.x + r.w
                            && r.y < other.y + other.h
                            && other.y < r.y + r.h)
                })
            {
                return Err(DesktopError::InvalidInput("invalid view region".into()));
            }
        }
        Ok(())
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.rect().is_some_and(|rect| rect.contains(x, y))
    }

    /// Map a source raster pixel into this tile's original pixel dimensions.
    pub fn source_pixel(&self, pixel: (i32, i32)) -> Result<(i32, i32), DesktopError> {
        let rect = self
            .rect()
            .ok_or_else(|| DesktopError::InvalidInput("region origin".into()))?;
        let size = (self.source_width, self.source_height);
        validate_source(rect, size)?;
        project(pixel, rect, raster(size))
    }
}

impl ObservationViewport {
    /// `roi` is in signed desktop pixels. Sizes are the actual raster sizes
    /// after capture and delivery, which may differ from requested maxima.
    pub fn new(
        view_id: ViewId,
        source: &ObservationStamp,
        roi: Rect,
        delivered_raster: (u32, u32),
        regions: Vec<ViewRegion>,
    ) -> Result<Self, DesktopError> {
        validate_source(source.bounds, source.raster)?;
        let crop = coverage(roi, source.bounds, raster(source.raster))?;
        let view = Self {
            view_id,
            source: source.observation,
            source_bounds: source.bounds,
            source_raster: source.raster,
            crop,
            delivered_raster,
            topology_revision: source.topology_revision,
            layout_revision: source.layout_revision,
            regions,
        };
        view.validate()?;
        Ok(view)
    }

    pub fn validate(&self) -> Result<(), DesktopError> {
        validate_source(self.source_bounds, self.delivered_raster)?;
        ViewRegion::validate_layout(&self.regions, self.source_raster)?;
        if !contains_rect(raster(self.source_raster), self.crop) {
            return Err(DesktopError::InvalidInput("invalid viewport crop".into()));
        }
        Ok(())
    }

    /// Project a delivered ROI back to the retained source. Render the new
    /// crop from that raster so the viewport never needs a chain of images.
    pub fn nested_crop(
        &self,
        view_id: ViewId,
        roi: Rect,
        delivered_raster: (u32, u32),
    ) -> Result<Self, DesktopError> {
        self.validate()?;
        NormPoint::from_pixel(raster(delivered_raster), 0, 0)?;
        Ok(Self {
            view_id,
            crop: coverage(roi, raster(self.delivered_raster), self.crop)?,
            delivered_raster,
            ..self.clone()
        })
    }

    /// Compute the revision for the next publication without changing
    /// an already issued view. Region order does not affect hit testing.
    pub fn next_layout_revision(
        &self,
        size: (u32, u32),
        regions: &[ViewRegion],
    ) -> Result<u64, DesktopError> {
        ViewRegion::validate_layout(regions, size)?;
        if self.source_raster == size && same_layout(&self.regions, regions) {
            return Ok(self.layout_revision);
        }
        self.layout_revision
            .checked_add(1)
            .ok_or_else(|| DesktopError::Unavailable("layout revision exhausted".into()))
    }

    pub fn to_view_pixel(&self, desktop: (i32, i32)) -> Result<(i32, i32), DesktopError> {
        self.validate()?;
        let pixel = project(desktop, self.source_bounds, raster(self.source_raster))?;
        project(pixel, self.crop, raster(self.delivered_raster))
    }

    pub fn to_source_pixel(&self, delivered: (i32, i32)) -> Result<(i32, i32), DesktopError> {
        self.validate()?;
        let pixel = project(delivered, raster(self.delivered_raster), self.crop)?;
        project(pixel, raster(self.source_raster), self.source_bounds)
    }
}

fn same_layout(a: &[ViewRegion], b: &[ViewRegion]) -> bool {
    a.len() == b.len() && a.iter().all(|r| b.contains(r))
}

/// Owner-held state for this recipient. Missing or evicted handles have no
/// delivery, even if the source metadata remains in the observation index.
pub struct ViewContext<'a> {
    pub source: &'a ObservationStamp,
    pub regions: &'a [ViewRegion],
    pub recipient: FrameRecipient,
    pub stream_generation: u64,
    pub delivered: Option<(&'a ObservationViewport, FrameDelivery)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedPoint<'a> {
    pub anchor: (i32, i32),
    pub region: Option<&'a ViewRegion>,
}

impl CoordinateSpace {
    /// For a second endpoint or a recheck, pass the original resolved region.
    pub fn resolve<'a>(
        self,
        point: NormPoint,
        context: &ViewContext<'a>,
        expected_region: Option<&ViewRegion>,
    ) -> Result<ResolvedPoint<'a>, RefusalCode> {
        use RefusalCode::{ObservationExpired, StaleContext, StaleTarget};
        let source = context.source;
        let bounds = raster(source.raster);
        ViewRegion::validate_layout(context.regions, source.raster).map_err(|_| StaleContext)?;
        let (anchor, pixel) = match self {
            Self::SourceNormalized => {
                let anchor = point.to_pixel(source.bounds).map_err(|_| StaleTarget)?;
                let pixel = project(anchor, source.bounds, bounds).map_err(|_| StaleTarget)?;
                (anchor, pixel)
            }
            Self::ViewNormalized(id) => {
                let (view, receipt) = context.delivered.ok_or(ObservationExpired)?;
                if view.view_id != id
                    || view.source != source.observation
                    || !clean_delivery(
                        receipt,
                        context.recipient,
                        context.stream_generation,
                        view.source,
                    )
                    || view.source_bounds != source.bounds
                    || view.source_raster != source.raster
                    || view.topology_revision != source.topology_revision
                    || view.layout_revision != source.layout_revision
                    || view.validate().is_err()
                    || !same_layout(&view.regions, context.regions)
                {
                    return Err(StaleContext);
                }
                // A singleton maps to zero for presentation, but cannot
                // identify a unique target on a collapsed source axis.
                let delivered = raster(view.delivered_raster);
                if (delivered.width == 1 && view.crop.width > 1)
                    || (delivered.height == 1 && view.crop.height > 1)
                    || (bounds.width == 1 && source.bounds.width > 1)
                    || (bounds.height == 1 && source.bounds.height > 1)
                {
                    return Err(StaleTarget);
                }
                let p = point.to_pixel(delivered).map_err(|_| StaleTarget)?;
                let pixel = project(p, delivered, view.crop).map_err(|_| StaleTarget)?;
                let anchor = project(pixel, bounds, source.bounds).map_err(|_| StaleTarget)?;
                (anchor, pixel)
            }
        };
        let region = context
            .regions
            .iter()
            .find(|r| r.contains(pixel.0, pixel.1));
        if (!context.regions.is_empty() && region.is_none())
            || expected_region.is_some_and(|r| Some(r) != region)
            || region.is_some_and(|r| {
                (r.w == 1 && r.source_width > 1) || (r.h == 1 && r.source_height > 1)
            })
        {
            return Err(StaleTarget);
        }
        Ok(ResolvedPoint { anchor, region })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{CoordinateMapper, MonitorInfo, index::fixtures::*},
        host::ClientId,
    };
    use RefusalCode::{ObservationExpired, StaleContext, StaleTarget};
    use tokio::time::Instant;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn context<'a>(source: &'a ObservationStamp, view: &'a ObservationViewport) -> ViewContext<'a> {
        let receipt = delivery(source.observation);
        ViewContext {
            source,
            regions: &view.regions,
            recipient: receipt.recipient,
            stream_generation: receipt.frame.stream_generation,
            delivered: Some((view, receipt)),
        }
    }

    #[test]
    fn mixed_dpi_nested_crop_keeps_real_origin_endpoints_and_inverse_tolerance() {
        let monitor = |id: &str, bounds, scale_factor| MonitorInfo {
            id: id.into(),
            bounds,
            scale_factor,
            primary: id == "right",
            work_area: None,
        };
        let mapper = CoordinateMapper::new(vec![
            monitor("left", rect(-1920, -240, 1920, 1080), 1.5),
            monitor("right", rect(0, 0, 960, 1360), 1.0),
        ])
        .unwrap();
        let source = stamp(1, Instant::now());
        assert_eq!(mapper.bounds(None).unwrap(), source.bounds);
        let outer = ObservationViewport::new(
            ViewId(1),
            &source,
            rect(-1809, -193, 1200, 824),
            (301, 207),
            vec![],
        )
        .unwrap();
        assert_eq!(outer.crop, rect(55, 23, 601, 413));
        let inner = outer
            .nested_crop(ViewId(2), rect(13, 7, 197, 135), (158, 109))
            .unwrap();
        assert_eq!(inner.crop, rect(80, 36, 395, 271));
        assert_eq!(inner.source, source.observation);
        assert_eq!(inner.source_bounds, source.bounds);
        assert_eq!(inner.source_raster, source.raster);
        assert_eq!(inner.layout_revision, source.layout_revision);
        assert_eq!(inner.topology_revision, source.topology_revision);
        for (view, desktop) in [((0, 0), (-1760, -168)), ((157, 108), (-972, 372))] {
            assert_eq!(inner.to_source_pixel(view).unwrap(), desktop);
            assert_eq!(inner.to_view_pixel(desktop).unwrap(), view);
        }
        // One half-pixel in the crop scales into desktop pixels, then
        // conversion to the desktop contributes its own half-pixel.
        let (sx, sy) = (2879.0 / 1439.0, 1599.0 / 799.0);
        for i in 0..158 {
            let j = i % 109;
            let (x, y) = inner.to_source_pixel((i, j)).unwrap();
            let ideal_x = (80.0 + f64::from(i) * 394.0 / 157.0) * sx;
            let ideal_y = (36.0 + f64::from(j) * 270.0 / 108.0) * sy;
            assert!((f64::from(x + 1920) - ideal_x).abs() <= 0.5 * sx + 0.5);
            assert!((f64::from(y + 240) - ideal_y).abs() <= 0.5 * sy + 0.5);
        }
        assert!(inner.to_source_pixel((158, 0)).is_err());
        assert!(inner.to_view_pixel((-1800, -168)).is_err());
        assert!(
            outer
                .nested_crop(ViewId(3), rect(-1, 0, 1, 1), (1, 1))
                .is_err()
        );
    }

    #[test]
    fn exact_half_pixel_rounds_up_after_subtracting_the_origin() {
        // (15 / 22) * 11 in floating point is just below 7.5.
        let from = rect(-40, 13, 23, 23);
        let to = rect(4, -12, 12, 12);
        assert_eq!(project((-25, 28), from, to).unwrap(), (12, -4));
    }

    #[test]
    fn coverage_rounds_each_half_open_edge_outward_by_less_than_one_pixel() {
        let from = rect(-111, -7, 37, 2);
        let to = rect(9, 2, 23, 1);
        for left in 0..37 {
            for right in left + 1..=37 {
                let c = coverage(rect(left - 111, -7, (right - left) as u32, 2), from, to).unwrap();
                let start = c.x - to.x;
                let end = start + c.width as i32;
                assert!((0..37).contains(&(left * 23 - start * 37)));
                assert!((0..37).contains(&(end * 37 - right * 23)));
            }
        }
        assert!(coverage(rect(-112, -7, 1, 2), from, to).is_err());
        assert!(coverage(rect(-111, -7, u32::MAX, 2), from, to).is_err());
        assert!(coverage(rect(-111, -7, 0, 2), from, to).is_err());
    }

    #[test]
    fn singleton_maps_to_zero_but_a_collapsed_target_is_ambiguous() {
        let mut s = stamp(1, Instant::now());
        s.bounds = rect(-9, -4, 1, 9);
        s.raster = (1, 9);
        let space = CoordinateSpace::ViewNormalized(ViewId(1));
        let p = NormPoint { x: 1.0, y: 1.0 };
        let one = ObservationViewport::new(ViewId(1), &s, s.bounds, (1, 4), vec![]).unwrap();
        assert_eq!(one.to_view_pixel((-9, 4)).unwrap(), (0, 3));
        assert_eq!(
            space.resolve(p, &context(&s, &one), None).unwrap().anchor,
            (-9, 4)
        );
        let collapsed = ObservationViewport {
            delivered_raster: (1, 1),
            ..one
        };
        assert_eq!(collapsed.to_source_pixel((0, 0)).unwrap(), (-9, -4));
        assert_eq!(
            space.resolve(p, &context(&s, &collapsed), None),
            Err(StaleTarget)
        );
    }

    #[test]
    fn tile_cap_overlap_and_layout_revision_include_original_dimensions() {
        let mut tiles: Vec<_> = (0..16).map(|i| tile(i * 720)).collect();
        let size = (17 * 720, 800);
        assert!(ViewRegion::validate_layout(&tiles, size).is_ok());
        tiles.push(tile(16 * 720));
        assert!(ViewRegion::validate_layout(&tiles, size).is_err());
        for invalid in [
            tile(719),
            tile(721),
            tile(u32::MAX),
            ViewRegion {
                id: "0".into(),
                ..tile(720)
            },
            ViewRegion { w: 0, ..tile(720) },
            ViewRegion {
                h: u32::MAX,
                ..tile(720)
            },
            ViewRegion {
                source_height: 0,
                ..tile(720)
            },
        ] {
            assert!(ViewRegion::validate_layout(&[tile(0), invalid], (1440, 800)).is_err());
        }
        let s = stamp(1, Instant::now());
        let view =
            ObservationViewport::new(ViewId(1), &s, s.bounds, s.raster, vec![tile(0), tile(720)])
                .unwrap();
        let mut next = [tile(720), tile(0)];
        assert_eq!(
            view.next_layout_revision(s.raster, &next).unwrap(),
            s.layout_revision
        );
        next[0].source_width = 1920;
        assert_eq!(
            view.next_layout_revision(s.raster, &next).unwrap(),
            s.layout_revision + 1
        );
    }

    #[test]
    fn seam_belongs_to_the_right_tile_only_and_cannot_extend_a_left_tile_drag() {
        let s = stamp(1, Instant::now());
        let right = ViewRegion {
            source_width: 1920,
            source_height: 1080,
            ..tile(720)
        };
        let view =
            ObservationViewport::new(ViewId(1), &s, s.bounds, s.raster, vec![tile(0), right])
                .unwrap();
        let ctx = context(&s, &view);
        let point = |x| NormPoint::from_pixel(raster(s.raster), x, 0).unwrap();
        for space in [
            CoordinateSpace::SourceNormalized,
            CoordinateSpace::ViewNormalized(view.view_id),
        ] {
            let left = space.resolve(point(719), &ctx, None).unwrap().region;
            assert_eq!(left, Some(&view.regions[0]));
            assert!(!left.unwrap().contains(720, 0));
            let right = space
                .resolve(point(720), &ctx, None)
                .unwrap()
                .region
                .unwrap();
            assert_eq!(right, &view.regions[1]);
            assert_eq!(right.source_pixel((720, 0)).unwrap(), (0, 0));
            assert_eq!(right.source_pixel((1439, 799)).unwrap(), (1919, 1079));
            assert_eq!(space.resolve(point(720), &ctx, left), Err(StaleTarget));
        }
    }

    #[test]
    fn expired_foreign_or_incompatible_views_never_fall_back_to_the_source() {
        let s = stamp(1, Instant::now());
        let v = ObservationViewport::new(
            ViewId(9),
            &s,
            rect(-1800, -120, 400, 300),
            (100, 75),
            vec![],
        )
        .unwrap();
        let space = CoordinateSpace::ViewNormalized(v.view_id);
        let p = NormPoint { x: 0.0, y: 0.0 };
        let ctx = context(&s, &v);
        let source = CoordinateSpace::default().resolve(p, &ctx, None).unwrap();
        assert_eq!(source.anchor, (-1920, -240));
        assert_eq!(space.resolve(p, &ctx, None).unwrap().anchor, (-1800, -120));
        let foreign = FrameRecipient::Client(ClientId(uuid::Uuid::from_u128(1)));
        assert_eq!(
            space.resolve(
                p,
                &ViewContext {
                    recipient: foreign,
                    ..ctx
                },
                None
            ),
            Err(StaleContext)
        );
        assert_eq!(
            space.resolve(
                p,
                &ViewContext {
                    delivered: None,
                    ..ctx
                },
                None
            ),
            Err(ObservationExpired)
        );
        for stale in [
            ObservationStamp {
                topology_revision: 10,
                ..s
            },
            ObservationStamp {
                layout_revision: 10,
                ..s
            },
            stamp(2, s.acquired_at),
        ] {
            assert_eq!(
                space.resolve(p, &context(&stale, &v), None),
                Err(StaleContext)
            );
        }
        assert_eq!(
            CoordinateSpace::ViewNormalized(ViewId(10)).resolve(p, &ctx, None),
            Err(StaleContext)
        );
        for x in [-0.01, 1.01, f64::NAN] {
            assert_eq!(
                space.resolve(NormPoint { x, y: 0.5 }, &ctx, None),
                Err(StaleTarget)
            );
        }
    }
}
