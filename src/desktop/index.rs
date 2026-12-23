//! Metadata survives raster eviction within a single binding.
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use tokio::time::Instant;

use super::{Rect, ViewRegion, viewport::validate_source};
use crate::{
    control::RefusalCode,
    decimal,
    models::{FrameDelivery, FrameRecipient, FrameView},
    surface::SurfaceBindingRef,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ObservationRef {
    #[serde(with = "decimal")]
    pub surface_id: u64,
    #[serde(with = "decimal")]
    pub observation_id: NonZeroU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObservationStamp {
    pub observation: ObservationRef,
    /// Local acquisition time. Neither Repeat nor ACK advances it.
    pub acquired_at: Instant,
    pub bounds: Rect,
    pub raster: (u32, u32),
    pub topology_revision: u64,
    pub layout_revision: u64,
    pub source_revision: u64,
    pub scene_revision: u64,
}

pub const INDEX_CAPACITY: usize = 64;

/// No rasters, titles, semantic strings or adapter payloads.
pub struct ObservationIndex {
    pub instance_id: uuid::Uuid,
    pub session_id: String,
    pub binding: SurfaceBindingRef,
    pub slots: [Option<ObservationStamp>; INDEX_CAPACITY],
    pub next: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObservationScope<'a> {
    pub instance_id: uuid::Uuid,
    pub session_id: &'a str,
    pub binding: SurfaceBindingRef,
}

/// Only a new, clean acquisition can publish an authoritative ID.
pub enum Publication {
    Capture(ObservationStamp),
    Heartbeat,
    Repeat,
}

/// Supplied by the Owner at admission. Neither delivery nor raster residency
/// can be inferred from a slot in the metadata ring.
pub struct ProposalEvidence<'a> {
    pub observation: ObservationRef,
    /// Result of checking the raster pool for this exact source.
    pub retained: Option<ObservationRef>,
    pub scene_revision: u64,
    pub recipient: FrameRecipient,
    pub stream_generation: u64,
    pub delivery: Option<FrameDelivery>,
    pub region: Option<&'a ViewRegion>,
    pub target_region: Option<&'a ViewRegion>,
}

pub(super) fn clean_delivery(
    delivery: FrameDelivery,
    recipient: FrameRecipient,
    stream_generation: u64,
    source: ObservationRef,
) -> bool {
    delivery.source == source
        && delivery.recipient == recipient
        && delivery.frame.stream_generation == stream_generation
        && !matches!(recipient, FrameRecipient::FrameTap(_))
        && matches!(
            delivery.view,
            FrameView::Clean | FrameView::CleanPostPointing
        )
}

#[derive(Clone, Copy, Debug)]
pub enum Freshness {
    Desktop,
    External {
        /// The local origin of `now_mono_us`, never the adapter's clock.
        instance_start: Instant,
        now_mono_us: u64,
        frame_period_us: u64,
        max_age_us: Option<u64>,
    },
}

impl ObservationIndex {
    pub fn new(scope: ObservationScope<'_>) -> Self {
        Self {
            instance_id: scope.instance_id,
            session_id: scope.session_id.to_owned(),
            binding: scope.binding,
            slots: [None; INDEX_CAPACITY],
            next: 0,
        }
    }

    fn check_scope(&self, scope: ObservationScope<'_>) -> Result<(), RefusalCode> {
        if self.instance_id != scope.instance_id
            || self.session_id != scope.session_id
            || self.binding != scope.binding
        {
            return Err(RefusalCode::StaleContext);
        }
        Ok(())
    }

    fn latest(&self) -> Option<&ObservationStamp> {
        self.slots[(self.next + INDEX_CAPACITY - 1) % INDEX_CAPACITY].as_ref()
    }

    pub fn publish(
        &mut self,
        scope: ObservationScope<'_>,
        publication: Publication,
    ) -> Result<(), RefusalCode> {
        self.check_scope(scope)?;
        let Publication::Capture(stamp) = publication else {
            return Ok(());
        };
        // The latest ID is also the high-water mark for all evicted IDs.
        if stamp.observation.surface_id != self.binding.surface_id
            || validate_source(stamp.bounds, stamp.raster).is_err()
            || self.latest().is_some_and(|last| {
                stamp.observation.observation_id <= last.observation.observation_id
                    || stamp.acquired_at < last.acquired_at
            })
        {
            return Err(RefusalCode::StaleContext);
        }
        self.slots[self.next] = Some(stamp);
        self.next = (self.next + 1) % INDEX_CAPACITY;
        Ok(())
    }

    /// A stamp can outlive its source image. Use `eligible` for dependent work.
    pub fn lookup(
        &self,
        scope: ObservationScope<'_>,
        source: ObservationRef,
    ) -> Result<&ObservationStamp, RefusalCode> {
        self.check_scope(scope)?;
        if source.surface_id != self.binding.surface_id {
            return Err(RefusalCode::StaleContext);
        }
        // In a full ring, next points at the oldest retained stamp. Gaps
        // within the retained range were never published in this scope.
        if self.slots[self.next]
            .is_some_and(|oldest| source.observation_id < oldest.observation.observation_id)
        {
            return Err(RefusalCode::ObservationExpired);
        }
        self.slots
            .iter()
            .flatten()
            .find(|stamp| stamp.observation == source)
            .ok_or(RefusalCode::StaleContext)
    }

    pub fn eligible(
        &self,
        scope: ObservationScope<'_>,
        evidence: &ProposalEvidence<'_>,
        freshness: Freshness,
    ) -> Result<&ObservationStamp, RefusalCode> {
        let stamp = self.lookup(scope, evidence.observation)?;
        let latest = self.latest().ok_or(RefusalCode::StaleContext)?;
        let delivered = evidence.delivery.ok_or(RefusalCode::StaleContext)?;
        if !clean_delivery(
            delivered,
            evidence.recipient,
            evidence.stream_generation,
            stamp.observation,
        ) || evidence.region != evidence.target_region
            || stamp.scene_revision != evidence.scene_revision
            || stamp.scene_revision != latest.scene_revision
            || stamp.source_revision != latest.source_revision
            || stamp.topology_revision != latest.topology_revision
            || stamp.layout_revision != latest.layout_revision
            || stamp.bounds != latest.bounds
            || stamp.raster != latest.raster
        {
            return Err(RefusalCode::StaleContext);
        }
        if evidence.retained.ok_or(RefusalCode::ObservationExpired)? != stamp.observation {
            return Err(RefusalCode::StaleContext);
        }
        if let Freshness::External {
            instance_start,
            now_mono_us,
            frame_period_us,
            max_age_us,
        } = freshness
        {
            // Normalize F0's process-local acquisition time only after checking
            // the instance. Elapsed ages and budgets use monotonic microseconds.
            let age = |capture: &ObservationStamp| {
                capture
                    .acquired_at
                    .checked_duration_since(instance_start)
                    .and_then(|d| u64::try_from(d.as_micros()).ok())
                    .and_then(|at| now_mono_us.checked_sub(at))
                    .ok_or(RefusalCode::StaleContext)
            };
            let stall_us = frame_period_us.saturating_mul(3).clamp(500_000, 2_000_000);
            if age(latest)? >= stall_us {
                return Err(RefusalCode::StreamStalled);
            }
            if age(stamp)? > max_age_us.unwrap_or(250_000).min(2_000_000) {
                return Err(RefusalCode::ObservationExpired);
            }
        }
        Ok(stamp)
    }
}

#[cfg(test)]
pub(super) mod fixtures {
    use super::*;
    use crate::{host::ClientId, surface::frame::FrameSequence};

    pub fn stamp(id: u64, acquired_at: Instant) -> ObservationStamp {
        ObservationStamp {
            observation: ObservationRef {
                surface_id: 5,
                observation_id: id.try_into().unwrap(),
            },
            acquired_at,
            bounds: Rect {
                x: -1920,
                y: -240,
                width: 2880,
                height: 1600,
            },
            raster: (1440, 800),
            topology_revision: 3,
            layout_revision: 6,
            source_revision: 7,
            scene_revision: 8,
        }
    }

    pub fn delivery(source: ObservationRef) -> FrameDelivery {
        FrameDelivery {
            recipient: FrameRecipient::Client(ClientId(uuid::Uuid::nil())),
            frame: FrameSequence {
                stream_generation: 1,
                sequence: 1,
            },
            source,
            view: FrameView::Clean,
            acknowledged_baseline: None,
        }
    }

    pub fn tile(x: u32) -> ViewRegion {
        ViewRegion {
            id: x.to_string(),
            x,
            y: 0,
            w: 720,
            h: 800,
            source_width: 1440,
            source_height: 1600,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fixtures::*, *};
    use RefusalCode::{ObservationExpired, StaleContext, StreamStalled};
    use std::time::Duration;

    fn scope() -> ObservationScope<'static> {
        ObservationScope {
            instance_id: uuid::Uuid::nil(),
            session_id: "session",
            binding: SurfaceBindingRef {
                surface_id: 5,
                binding_generation: 2,
            },
        }
    }

    fn proposal(s: ObservationStamp) -> ProposalEvidence<'static> {
        let receipt = delivery(s.observation);
        ProposalEvidence {
            observation: s.observation,
            retained: Some(s.observation),
            scene_revision: s.scene_revision,
            recipient: receipt.recipient,
            stream_generation: receipt.frame.stream_generation,
            delivery: Some(receipt),
            region: None,
            target_region: None,
        }
    }

    #[test]
    fn wrap_keeps_only_metadata_and_never_reissues_an_evicted_id() {
        let start = Instant::now();
        let mut index = ObservationIndex::new(scope());
        for id in 1..=65 {
            index
                .publish(scope(), Publication::Capture(stamp(id, start)))
                .unwrap();
        }
        let old = stamp(1, start);
        assert_eq!(index.next, 1);
        assert_eq!(index.slots.iter().flatten().count(), 64);
        assert_eq!(
            index.lookup(scope(), old.observation),
            Err(ObservationExpired)
        );
        assert_eq!(
            index.publish(scope(), Publication::Capture(old)),
            Err(StaleContext)
        );
        let second = stamp(2, start);
        assert_eq!(index.lookup(scope(), second.observation), Ok(&second));
        let mut evidence = proposal(second);
        evidence.retained = None;
        assert_eq!(
            index.eligible(scope(), &evidence, Freshness::Desktop),
            Err(ObservationExpired)
        );
        assert_eq!(
            index.lookup(scope(), stamp(66, start).observation),
            Err(StaleContext)
        );
    }

    #[test]
    fn scope_and_source_are_checked_before_time_or_reuse() {
        let start = Instant::now();
        let mut index = ObservationIndex::new(scope());
        let s = stamp(1, start);
        index.publish(scope(), Publication::Capture(s)).unwrap();
        for foreign in [
            ObservationScope {
                instance_id: uuid::Uuid::from_u128(1),
                ..scope()
            },
            ObservationScope {
                session_id: "other",
                ..scope()
            },
            ObservationScope {
                binding: SurfaceBindingRef {
                    binding_generation: 3,
                    ..scope().binding
                },
                ..scope()
            },
        ] {
            assert_eq!(index.lookup(foreign, s.observation), Err(StaleContext));
            assert_eq!(
                index.publish(foreign, Publication::Capture(stamp(2, start))),
                Err(StaleContext)
            );
        }
        let mut bad = stamp(2, start);
        bad.observation.surface_id += 1;
        assert_eq!(
            index.publish(scope(), Publication::Capture(bad)),
            Err(StaleContext)
        );
        bad = stamp(2, start);
        bad.raster.1 = 0;
        assert_eq!(
            index.publish(scope(), Publication::Capture(bad)),
            Err(StaleContext)
        );
        assert_eq!(index.next, 1);
    }

    #[test]
    fn dependent_work_needs_a_compatible_clean_delivery_and_the_same_region() {
        let now = Instant::now();
        let mut index = ObservationIndex::new(scope());
        let s = stamp(1, now);
        index.publish(scope(), Publication::Capture(s)).unwrap();
        let d = delivery(s.observation);
        let check = |e| index.eligible(scope(), &e, Freshness::Desktop);
        let (left, right) = (tile(0), tile(720));
        for e in [
            ProposalEvidence {
                stream_generation: d.frame.stream_generation + 1,
                ..proposal(s)
            },
            ProposalEvidence {
                delivery: None,
                ..proposal(s)
            },
            ProposalEvidence {
                scene_revision: s.scene_revision + 1,
                ..proposal(s)
            },
            ProposalEvidence {
                delivery: Some(FrameDelivery {
                    view: FrameView::Decorated,
                    ..d
                }),
                ..proposal(s)
            },
            ProposalEvidence {
                delivery: Some(delivery(stamp(2, now).observation)),
                ..proposal(s)
            },
            ProposalEvidence {
                region: Some(&left),
                target_region: Some(&right),
                ..proposal(s)
            },
        ] {
            assert_eq!(check(e), Err(StaleContext));
        }
        assert_eq!(check(proposal(s)), Ok(&s));
        let next = stamp(2, now);
        for change in [
            ObservationStamp {
                layout_revision: 9,
                ..next
            },
            ObservationStamp {
                source_revision: 9,
                ..next
            },
            ObservationStamp {
                topology_revision: 9,
                ..next
            },
            ObservationStamp {
                scene_revision: 9,
                ..next
            },
        ] {
            let mut changed = ObservationIndex::new(scope());
            for capture in [s, change] {
                changed
                    .publish(scope(), Publication::Capture(capture))
                    .unwrap();
            }
            assert_eq!(
                changed.eligible(scope(), &proposal(s), Freshness::Desktop),
                Err(StaleContext)
            );
        }
    }

    #[test]
    fn default_dynamic_age_is_independent_of_capture_stalls_and_human_review() {
        let start = Instant::now();
        let s = stamp(1, start);
        let mut index = ObservationIndex::new(scope());
        index.publish(scope(), Publication::Capture(s)).unwrap();
        let fresh = |now_mono_us| Freshness::External {
            instance_start: start,
            now_mono_us,
            frame_period_us: 33_333,
            max_age_us: None,
        };
        let e = proposal(s);
        assert_eq!(index.eligible(scope(), &e, fresh(250_000)), Ok(&s));
        assert_eq!(
            index.eligible(scope(), &e, fresh(250_001)),
            Err(ObservationExpired)
        );
        index.publish(scope(), Publication::Heartbeat).unwrap();
        index.publish(scope(), Publication::Repeat).unwrap();
        assert_eq!(
            index.eligible(scope(), &e, fresh(500_000)),
            Err(StreamStalled)
        );
        assert_eq!(index.eligible(scope(), &e, Freshness::Desktop), Ok(&s));
        assert_eq!(index.next, 1);
        let newer = stamp(2, start + Duration::from_millis(490));
        index.publish(scope(), Publication::Capture(newer)).unwrap();
        assert_eq!(
            index.eligible(scope(), &e, fresh(500_000)),
            Err(ObservationExpired)
        );
        assert_eq!(
            index.eligible(scope(), &proposal(newer), fresh(500_000)),
            Ok(&newer)
        );
        assert_eq!(index.eligible(scope(), &e, fresh(1)), Err(StaleContext));
    }

    #[test]
    fn stall_uses_three_periods_and_both_external_limits_cap_at_two_seconds() {
        let start = Instant::now();
        let s = stamp(1, start);
        let mut index = ObservationIndex::new(scope());
        index.publish(scope(), Publication::Capture(s)).unwrap();
        let fresh = |now_mono_us, frame_period_us| Freshness::External {
            instance_start: start,
            now_mono_us,
            frame_period_us,
            max_age_us: Some(3_000_000),
        };
        let e = proposal(s);
        assert_eq!(index.eligible(scope(), &e, fresh(599_999, 200_000)), Ok(&s));
        assert_eq!(
            index.eligible(scope(), &e, fresh(600_000, 200_000)),
            Err(StreamStalled)
        );
        assert_eq!(
            index.eligible(scope(), &e, fresh(2_000_000, u64::MAX)),
            Err(StreamStalled)
        );
        let newer = stamp(2, start + Duration::from_secs(2));
        index.publish(scope(), Publication::Capture(newer)).unwrap();
        assert_eq!(index.eligible(scope(), &e, fresh(2_000_000, 1)), Ok(&s));
        assert_eq!(
            index.eligible(scope(), &e, fresh(2_000_001, 1)),
            Err(ObservationExpired)
        );
    }
}
