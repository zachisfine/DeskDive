//! Capture priority in descending order. Each recipient has independent pacing.
use std::time::Duration;

use tokio::time::Instant;

use super::frame::{DEFAULT_FPS, FrameAck, MAX_FPS};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CapturePriority {
    ReviewOrRecheck,
    VerificationOrContinuation,
    Inference,
    FrameTap,
    Passive,
}

/// One per recipient. Repeated requests coalesce without buffering captures.
pub struct FramePacer {
    limit: u8,
    fps: u8,
    last: Option<Instant>,
    pending: Option<CapturePriority>,
}

impl Default for FramePacer {
    fn default() -> Self {
        Self::new(DEFAULT_FPS)
    }
}

impl FramePacer {
    pub fn new(max_fps: u8) -> Self {
        let limit = max_fps.clamp(1, MAX_FPS);
        Self {
            limit,
            fps: limit,
            last: None,
            pending: None,
        }
    }

    pub fn request(&mut self, priority: CapturePriority) {
        self.pending = Some(self.pending.map_or(priority, |p| p.min(priority)));
    }

    pub fn cancel(&mut self) {
        self.pending = None;
    }

    /// Feed only accepted ACKs and local successor replacement dispositions.
    pub fn feedback(&mut self, ack: FrameAck) {
        self.fps = match ack {
            FrameAck::Skipped(_) => (self.fps / 2).max(1),
            FrameAck::Delivered(_) => (self.fps + 1).min(self.limit),
        };
    }

    /// Idle recipients need no timer. Round up to respect the negotiated cap.
    pub fn due_at(&self, now: Instant) -> Option<Instant> {
        self.pending?;
        let period = Duration::from_nanos(1_000_000_000u64.div_ceil(self.fps.into()));
        Some(self.last.map_or(now, |last| last + period))
    }

    /// Select one due request without waiting for any delivery. At equal
    /// priority, serve the least recently sampled recipient first.
    pub fn next_capture(recipients: &mut [Self], now: Instant) -> Option<(usize, CapturePriority)> {
        Self::next_recipient(recipients.iter_mut().enumerate(), now)
    }

    /// Preserve the caller's recipient identity across scheduling. Each
    /// recipient owns its pacer, independently of other deliveries and ACKs.
    pub fn next_recipient<'a, R>(
        recipients: impl IntoIterator<Item = (R, &'a mut Self)>,
        now: Instant,
    ) -> Option<(R, CapturePriority)> {
        let (index, recipient) = recipients
            .into_iter()
            .filter(|(_, r)| r.due_at(now).is_some_and(|due| due <= now))
            .min_by_key(|(_, r)| (r.pending, r.last))?;
        recipient.last = Some(now);
        Some((index, recipient.pending.take()?))
    }
}

#[cfg(test)]
mod tests {
    use super::{CapturePriority::*, *};
    use crate::surface::frame::FrameSequence;

    #[test]
    fn passive_work_yields_and_cancelled_requests_do_not_wake() {
        let now = Instant::now();
        let mut recipients = [
            Passive,
            FrameTap,
            Inference,
            VerificationOrContinuation,
            ReviewOrRecheck,
        ]
        .map(|priority| {
            let mut pacer = FramePacer::default();
            pacer.request(priority);
            pacer
        });
        for index in (1..5).rev() {
            assert_eq!(
                FramePacer::next_capture(&mut recipients, now).unwrap().0,
                index
            );
        }
        recipients[0].cancel();
        assert_eq!(recipients[0].due_at(now), None);
        assert_eq!(FramePacer::next_capture(&mut recipients, now), None);
    }

    #[test]
    fn stalled_tap_backs_off_without_delaying_inference_or_review() {
        let now = Instant::now();
        let mut recipients = [FramePacer::default(), FramePacer::new(u8::MAX)];
        recipients[0].request(FrameTap);
        recipients[1].request(Inference);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, now),
            Some((1, Inference))
        );
        assert_eq!(
            FramePacer::next_capture(&mut recipients, now),
            Some((0, FrameTap))
        );
        recipients[0].request(FrameTap);
        recipients[1].request(Inference);
        let tap_due = recipients[0].due_at(now).unwrap();
        let inference_due = recipients[1].due_at(now).unwrap();
        assert_eq!(tap_due - now, Duration::from_nanos(66_666_667));
        assert_eq!(inference_due - now, Duration::from_nanos(33_333_334));
        let frame = FrameSequence {
            stream_generation: 1,
            sequence: 4,
        };
        recipients[0].feedback(FrameAck::Skipped(frame));
        let delayed = recipients[0].due_at(now).unwrap();
        assert!(delayed > tap_due);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, inference_due),
            Some((1, Inference))
        );
        assert_eq!(FramePacer::next_capture(&mut recipients, tap_due), None);
        recipients[1].request(ReviewOrRecheck);
        recipients[1].request(Inference);
        assert_eq!(
            FramePacer::next_capture(&mut recipients, delayed),
            Some((1, ReviewOrRecheck))
        );
        recipients[0].feedback(FrameAck::Delivered(frame));
        assert!(recipients[0].due_at(now).unwrap() < delayed);
    }
}
