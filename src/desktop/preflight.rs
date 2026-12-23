//! Evidence for the effect edge, independent of semantic traversal.
use super::{NormPoint, ObservationRef, Rect, ViewRegion, viewport::ResolvedPoint};
use crate::surface::{SurfaceBindingRef, SurfaceKind};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowGeometry {
    pub outer_bounds: Rect,
    /// Presentation and hit testing only. Capture retains its own origin.
    pub visible_frame_bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowIdentity {
    pub id: String,
    pub app: Option<String>,
    pub process_id: Option<u32>,
    pub lifetime: Option<String>,
}

impl From<&super::WindowInfo> for WindowIdentity {
    fn from(window: &super::WindowInfo) -> Self {
        Self {
            id: window.id.clone(),
            app: window.app.clone(),
            process_id: None,
            lifetime: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceEvidence {
    pub binding: SurfaceBindingRef,
    pub topology_revision: u64,
    pub layout_revision: u64,
    pub source_revision: u64,
    pub foreground: Option<WindowIdentity>,
    pub geometry: Option<WindowGeometry>,
    pub hit: Option<WindowIdentity>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetBinding {
    pub observation: ObservationRef,
    pub evidence: SurfaceEvidence,
    /// Intended press or scroll point in source desktop pixels.
    pub anchor: Option<(i32, i32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckResult {
    Matched,
    Changed,
    Unavailable,
}

impl WindowGeometry {
    fn valid(self) -> bool {
        let valid = |b: Rect| NormPoint::from_pixel(b, b.x, b.y).is_ok();
        valid(self.outer_bounds) && self.visible_frame_bounds.is_none_or(valid)
    }
}

fn identity_available(
    original: Option<&WindowIdentity>,
    live: Option<&WindowIdentity>,
    required: bool,
) -> bool {
    let Some(original) = original else {
        return !required;
    };
    let Some(live) = live else {
        return false;
    };
    if original.id.trim().is_empty() || live.id.trim().is_empty() {
        return false;
    }
    // A different native ID already proves drift, even if the popup
    // does not supply all the old window's metadata.
    original.id != live.id
        || ((original.app.is_none() || live.app.is_some())
            && (original.process_id.is_none() || live.process_id.is_some())
            && (original.lifetime.is_none() || live.lifetime.is_some()))
}

impl TargetBinding {
    /// Compare both approval and effect-edge samples against the same pin.
    /// `sampled` identifies the physical point actually probed, with its tile
    /// resolved in the source raster. Never infer it from the current cursor.
    pub fn check(
        &self,
        kind: SurfaceKind,
        region: Option<&ViewRegion>,
        live: &SurfaceEvidence,
        sampled: Option<&ResolvedPoint<'_>>,
    ) -> CheckResult {
        use CheckResult::{Changed, Matched, Unavailable};
        let original = &self.evidence;
        if self.observation.surface_id != original.binding.surface_id
            || live.binding != original.binding
            || live.topology_revision != original.topology_revision
            || live.layout_revision != original.layout_revision
            || live.source_revision != original.source_revision
        {
            return Changed;
        }
        let native = kind == SurfaceKind::Native;
        let sampled_region = sampled.and_then(|p| p.region);
        if kind == SurfaceKind::ExternalCapture
            || (self.anchor.is_some() && sampled.is_none())
            || (region.is_some() && sampled_region.is_none())
            || !identity_available(
                original.foreground.as_ref(),
                live.foreground.as_ref(),
                native,
            )
            || !identity_available(
                original.hit.as_ref(),
                live.hit.as_ref(),
                native && self.anchor.is_some(),
            )
            || (native && original.geometry.is_none())
        {
            return Unavailable;
        }
        if let Some(before) = original.geometry {
            let Some(now) = live.geometry else {
                return Unavailable;
            };
            if !before.valid()
                || !now.valid()
                || (before.visible_frame_bounds.is_some() && now.visible_frame_bounds.is_none())
            {
                return Unavailable;
            }
            // Foreground bounds say nothing about a separately hit window.
            let visible = now.visible_frame_bounds.unwrap_or(now.outer_bounds);
            if let (Some((x, y)), Some(hit), Some(focus)) =
                (self.anchor, &live.hit, &live.foreground)
                && hit.id == focus.id
                && !visible.contains(x, y)
            {
                return Changed;
            }
        }
        if self.anchor != sampled.map(|p| p.anchor)
            || region != sampled_region
            || original.foreground != live.foreground
            || original.geometry != live.geometry
            || original.hit != live.hit
        {
            return Changed;
        }
        Matched
    }
}

/// Caller-supplied measurements only. Motion and release do not run probes.
#[derive(Default, Debug)]
pub struct PreflightTiming {
    pub motion_probes: usize,
    pub longest_press: Duration,
}

impl PreflightTiming {
    pub fn record_motion(&mut self, blocking_probes: usize) {
        self.motion_probes += blocking_probes;
    }

    pub fn record_press(&mut self, elapsed: Duration) {
        self.longest_press = self.longest_press.max(elapsed);
    }

    pub fn within_budget(&self) -> bool {
        self.motion_probes == 0 && self.longest_press <= Duration::from_millis(8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::index::fixtures::{stamp, tile};
    use CheckResult::{Changed, Matched, Unavailable};
    use SurfaceKind::{ExternalCapture, ExternalControl, Native};
    use tokio::time::Instant;

    fn pin() -> TargetBinding {
        let s = stamp(1, Instant::now());
        let window = WindowIdentity {
            id: "42".into(),
            app: Some("editor".into()),
            process_id: Some(12),
            lifetime: Some("first".into()),
        };
        TargetBinding {
            observation: s.observation,
            anchor: Some((-100, 40)),
            evidence: SurfaceEvidence {
                binding: SurfaceBindingRef {
                    surface_id: s.observation.surface_id,
                    binding_generation: 1,
                },
                topology_revision: s.topology_revision,
                layout_revision: s.layout_revision,
                source_revision: s.source_revision,
                foreground: Some(window.clone()),
                geometry: Some(WindowGeometry {
                    outer_bounds: Rect {
                        x: -208,
                        y: -8,
                        width: 216,
                        height: 116,
                    },
                    visible_frame_bounds: Some(Rect {
                        x: -200,
                        y: 0,
                        width: 200,
                        height: 100,
                    }),
                }),
                hit: Some(window),
            },
        }
    }

    fn sample(target: &TargetBinding) -> ResolvedPoint<'static> {
        ResolvedPoint {
            anchor: target.anchor.unwrap(),
            region: None,
        }
    }

    #[test]
    fn popup_after_approval_or_replaced_window_invalidates_the_press() {
        let target = pin();
        let point = sample(&target);
        let check = |live: &SurfaceEvidence| target.check(Native, None, live, Some(&point));
        let mut live = target.evidence.clone();
        assert_eq!(check(&live), Matched);
        live.hit.as_mut().unwrap().id = "popup".into();
        live.hit.as_mut().unwrap().lifetime = None;
        assert_eq!(check(&live), Changed);
        live = target.evidence.clone();
        live.foreground.as_mut().unwrap().lifetime = Some("replaced".into());
        assert_eq!(check(&live), Changed);
        live = target.evidence.clone();
        live.hit.as_mut().unwrap().process_id = None;
        assert_eq!(check(&live), Unavailable);
        assert_eq!(
            target.check(Native, None, &target.evidence, None),
            Unavailable
        );
        let displaced = ResolvedPoint {
            anchor: (-99, 40),
            region: None,
        };
        assert_eq!(
            target.check(Native, None, &target.evidence, Some(&displaced)),
            Changed
        );
    }

    #[test]
    fn equality_cannot_supply_missing_native_evidence() {
        let mut target = pin();
        let point = sample(&target);
        let original = target.evidence.clone();
        for incomplete in [
            SurfaceEvidence {
                foreground: None,
                ..original.clone()
            },
            SurfaceEvidence {
                geometry: None,
                ..original.clone()
            },
            SurfaceEvidence {
                hit: None,
                ..original.clone()
            },
        ] {
            target.evidence = incomplete;
            assert_eq!(
                target.check(Native, None, &target.evidence, Some(&point)),
                Unavailable
            );
        }
        // A focus-only effect has no hit probe.
        target.anchor = None;
        target.evidence = SurfaceEvidence {
            hit: None,
            ..original
        };
        assert_eq!(target.check(Native, None, &target.evidence, None), Matched);
    }

    #[test]
    fn binding_revisions_and_both_window_rectangles_are_pinned() {
        let target = pin();
        let point = sample(&target);
        let original = &target.evidence;
        let check = |live: &SurfaceEvidence| target.check(Native, None, live, Some(&point));
        let changes: [fn(&mut SurfaceEvidence); 6] = [
            |s| s.binding.binding_generation += 1,
            |s| s.topology_revision += 1,
            |s| s.layout_revision += 1,
            |s| s.source_revision += 1,
            |s| s.geometry.as_mut().unwrap().outer_bounds.x += 1,
            |s| {
                s.geometry
                    .as_mut()
                    .unwrap()
                    .visible_frame_bounds
                    .as_mut()
                    .unwrap()
                    .width -= 1
            },
        ];
        for change in changes {
            let mut live = original.clone();
            change(&mut live);
            assert_eq!(check(&live), Changed);
        }
        let mut live = original.clone();
        live.geometry.as_mut().unwrap().visible_frame_bounds = None;
        assert_eq!(check(&live), Unavailable);
        let shadow = TargetBinding {
            anchor: Some((-204, 40)),
            ..target
        };
        assert_eq!(
            shadow.check(Native, None, &shadow.evidence, Some(&sample(&shadow))),
            Changed
        );
    }

    #[test]
    fn external_anchor_requires_the_same_tile_and_control_binding() {
        let mut target = pin();
        target.evidence.foreground = None;
        target.evidence.geometry = None;
        target.evidence.hit = None;
        let (left, right) = (tile(0), tile(720));
        let check = |kind, region| {
            let sampled = ResolvedPoint {
                anchor: target.anchor.unwrap(),
                region,
            };
            target.check(kind, Some(&right), &target.evidence, Some(&sampled))
        };
        assert_eq!(check(ExternalControl, Some(&right)), Matched);
        assert_eq!(check(ExternalControl, Some(&left)), Changed);
        assert_eq!(check(ExternalControl, None), Unavailable);
        assert_eq!(check(ExternalCapture, Some(&right)), Unavailable);
    }

    #[test]
    fn motion_allows_no_blocking_probes_and_each_press_gets_eight_ms() {
        let mut timing = PreflightTiming::default();
        timing.record_motion(0);
        timing.record_press(Duration::from_millis(8));
        timing.record_press(Duration::from_millis(1));
        assert_eq!(timing.longest_press, Duration::from_millis(8));
        assert!(timing.within_budget());
        timing.record_press(Duration::from_micros(8001));
        assert!(!timing.within_budget());
        let mut motion = PreflightTiming::default();
        motion.record_motion(1);
        assert!(!motion.within_budget());
    }
}
