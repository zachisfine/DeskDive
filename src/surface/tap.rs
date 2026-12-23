//! One local clean-only subscriber per Session.
use super::{
    frame::{EncodedFrame, FrameAck, FrameBudget, FrameChannel, FrameError, LocalFrame},
    local::{ConnectionBinding, ConnectionScope},
};
use crate::{
    config::PrivacySettings,
    control::SessionState,
    desktop::{CheckResult, EntryState, Rect},
    models::FrameView,
    overlay::CaptureStrategy,
};

/// A hide-only fallback cannot keep the sharing indicator visible during capture.
pub(crate) fn keeps_indicator_visible((_, strategy): (f32, CaptureStrategy)) -> bool {
    matches!(
        strategy,
        CaptureStrategy::Native | CaptureStrategy::Reconstruct
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameTapState {
    #[default]
    Disabled,
    Available,
    Sharing,
    Revoked,
}

/// A single check of the complete pre-crop source. The focused entry probe
/// cannot establish that all background content is nonsensitive.
pub struct TapEvidence {
    source: Rect,
    clear: bool,
}

impl TapEvidence {
    pub fn check(
        source: Rect,
        capture_exclusion: CheckResult,
        entry: EntryState,
        privacy: &PrivacySettings,
        check_app_exclusion: impl FnOnce(Rect, &[String]) -> CheckResult,
    ) -> Self {
        let clear = capture_exclusion == CheckResult::Matched
            && entry == EntryState::Clear
            && (privacy.excluded_apps.is_empty()
                || check_app_exclusion(source, &privacy.excluded_apps) == CheckResult::Matched);
        Self { source, clear }
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TapError {
    #[error("frame sharing unavailable")]
    Unavailable,
    #[error(transparent)]
    Frame(#[from] FrameError),
}

pub struct FrameTap {
    state: FrameTapState,
    suspended: bool,
    subscriber: Option<ConnectionBinding>,
    frames: FrameChannel,
}

impl FrameTap {
    pub fn new(budget: FrameBudget) -> Self {
        Self {
            state: FrameTapState::Disabled,
            suspended: false,
            subscriber: None,
            frames: FrameChannel::new(budget),
        }
    }

    /// The HUD indicates active sharing only in the Sharing state.
    pub fn state(&self) -> FrameTapState {
        self.state
    }

    /// Operator action only. A peer cannot enable sharing by connecting.
    pub fn enable(&mut self) {
        if !self.suspended && self.subscriber.is_none() {
            self.state = FrameTapState::Available;
        }
    }

    /// The local transport authenticates the peer and issues the binding.
    pub fn subscribe(
        &mut self,
        binding: ConnectionBinding,
        evidence: TapEvidence,
    ) -> Result<(), TapError> {
        if self.state != FrameTapState::Available || binding.scope != ConnectionScope::FrameTap {
            return Err(TapError::Unavailable);
        }
        self.check(evidence, None)?;
        self.subscriber = Some(binding);
        self.state = FrameTapState::Sharing;
        Ok(())
    }

    fn check(&mut self, evidence: TapEvidence, source: Option<Rect>) -> Result<(), TapError> {
        if !evidence.clear || source.is_some_and(|bounds| bounds != evidence.source) {
            self.revoke();
            return Err(TapError::Unavailable);
        }
        Ok(())
    }

    /// Only the clean source is eligible. Never enqueue a review or recording
    /// composite, a conversational cue or a derived presentation layer.
    pub fn enqueue(
        &mut self,
        frame: LocalFrame,
        view: FrameView,
        evidence: TapEvidence,
    ) -> Result<Option<FrameAck>, TapError> {
        let peer = self.subscriber.as_ref().ok_or(TapError::Unavailable)?;
        if peer.surface != frame.metadata.binding || view != FrameView::Clean {
            self.revoke();
            return Err(TapError::Unavailable);
        }
        self.check(evidence, Some(frame.metadata.bounds))?;
        Ok(self.frames.enqueue(frame)?)
    }

    /// Recheck immediately before handing bytes to the bound transport,
    /// including repeats and a stalled recipient waiting for an ACK.
    pub fn next_record(
        &mut self,
        peer: &ConnectionBinding,
        evidence: TapEvidence,
    ) -> Result<Option<EncodedFrame>, TapError> {
        if self.subscriber.as_ref() != Some(peer) {
            return Err(TapError::Unavailable);
        }
        let source = self
            .frames
            .mailbox()
            .successor
            .as_ref()
            .map(|f| f.metadata.bounds);
        self.check(evidence, source)?;
        Ok(self.frames.encode_next()?)
    }

    /// Tap-local only. No FrameDelivery or inference barrier is produced.
    pub fn acknowledge(&mut self, peer: &ConnectionBinding, ack: FrameAck) -> Result<(), TapError> {
        if self.subscriber.as_ref() != Some(peer) {
            return Err(TapError::Unavailable);
        }
        Ok(self.frames.acknowledge(ack)?)
    }

    pub fn disconnect(&mut self, peer: &ConnectionBinding) {
        if self.subscriber.as_ref() == Some(peer) {
            self.revoke();
            self.state = FrameTapState::Available;
        }
    }

    pub fn on_session_state(&mut self, state: SessionState) {
        self.suspended = matches!(
            state,
            SessionState::Paused | SessionState::Reviewing | SessionState::Terminated
        );
        if self.suspended {
            self.revoke();
        }
    }

    /// Call synchronously on takeover or evidence loss, before async cleanup.
    pub fn revoke(&mut self) {
        self.subscriber = None;
        self.frames.retire();
        if self.state != FrameTapState::Disabled {
            self.state = FrameTapState::Revoked;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::ClientId,
        surface::{
            SurfaceBindingRef,
            frame::{FrameFormat, FrameMetadata, FrameSequence},
        },
    };
    use std::sync::Arc;
    use uuid::Uuid;

    const SOURCE: Rect = Rect {
        x: -10,
        y: 0,
        width: 8,
        height: 4,
    };
    const BINDING: SurfaceBindingRef = SurfaceBindingRef {
        surface_id: 1,
        binding_generation: 7,
    };

    fn peer() -> ConnectionBinding {
        ConnectionBinding {
            instance_id: Uuid::nil(),
            session_id: "session".into(),
            registration_id: ClientId(Uuid::nil()),
            connection_id: 1,
            surface: BINDING,
            scope: ConnectionScope::FrameTap,
        }
    }

    fn clear() -> TapEvidence {
        TapEvidence::check(
            SOURCE,
            CheckResult::Matched,
            EntryState::Clear,
            &PrivacySettings::default(),
            |_, _| panic!("no probe with an empty exclusion list"),
        )
    }

    fn sharing(budget: FrameBudget) -> FrameTap {
        let mut tap = FrameTap::new(budget);
        tap.enable();
        tap.subscribe(peer(), clear()).unwrap();
        tap
    }

    fn id(sequence: u64) -> FrameSequence {
        FrameSequence {
            stream_generation: 1,
            sequence,
        }
    }

    fn frame(sequence: u64, repeat: bool) -> LocalFrame {
        LocalFrame {
            metadata: FrameMetadata {
                binding: BINDING,
                frame: id(sequence),
                bounds: SOURCE,
                width: 2,
                height: 2,
                layout_revision: 1,
                source_revision: 1,
                repeat_base: repeat.then_some(id(1)),
            },
            format: if repeat {
                FrameFormat::Rept
            } else {
                FrameFormat::Rgb3
            },
            payload: if repeat {
                Arc::from([])
            } else {
                Arc::from([0; 12])
            },
        }
    }

    fn base(tap: &mut FrameTap) {
        tap.enqueue(frame(1, false), FrameView::Clean, clear())
            .unwrap();
        assert!(tap.next_record(&peer(), clear()).unwrap().is_some());
        tap.acknowledge(&peer(), FrameAck::Delivered(id(1)))
            .unwrap();
    }

    #[test]
    fn only_one_authorized_local_recipient_while_visibly_enabled() {
        let mut tap = FrameTap::new(FrameBudget::default());
        assert_eq!(tap.state(), FrameTapState::Disabled);
        assert_eq!(tap.subscribe(peer(), clear()), Err(TapError::Unavailable));
        tap.enable();
        assert_eq!(tap.state(), FrameTapState::Available);
        let mut other = peer();
        other.scope = ConnectionScope::Controller;
        assert!(tap.subscribe(other, clear()).is_err());
        tap.subscribe(peer(), clear()).unwrap();
        assert_eq!(tap.state(), FrameTapState::Sharing);
        let mut other = peer();
        other.connection_id += 1;
        assert!(tap.subscribe(other.clone(), clear()).is_err());
        tap.enqueue(frame(1, false), FrameView::Clean, clear())
            .unwrap();
        assert!(tap.next_record(&other, clear()).is_err());
        let record = tap.next_record(&peer(), clear()).unwrap().unwrap();
        assert!(tap.acknowledge(&other, FrameAck::Delivered(id(1))).is_err());
        tap.acknowledge(&peer(), FrameAck::Delivered(id(1)))
            .unwrap();
        // The tap receipt creates no base on an inference recipient's channel.
        let mut independent = FrameChannel::new(FrameBudget::default());
        independent.decode(record.as_ref()).unwrap();
        assert_eq!(independent.acknowledged_base(), None);
        tap.disconnect(&other);
        assert_eq!(tap.state(), FrameTapState::Sharing);
        tap.disconnect(&peer());
        assert_eq!(tap.state(), FrameTapState::Available);
        assert_eq!(tap.frames.acknowledged_base(), None);
    }

    #[tokio::test]
    async fn status_and_admission_require_a_visible_indicator_during_capture() {
        use crate::{
            control::{ControlConfig, start_control},
            desktop::FakeDesktop,
            models::routing::build_models,
            overlay::{NoopOverlay, Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene},
        };
        use futures::{future::BoxFuture, stream::BoxStream};

        struct Hud(NoopOverlay, Option<CaptureStrategy>);
        impl Overlay for Hud {
            fn presentation_slot(&self) -> &PresentationSlot {
                self.0.presentation_slot()
            }
            fn is_visible_surface(&self) -> bool {
                true
            }
            fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
                self.1.map(|strategy| (1., strategy))
            }
            fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
                self.0.present(scene)
            }
            fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
                self.0.events()
            }
            fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
                self.0.hide_for_capture()
            }
            fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
                self.0.restore_after_capture()
            }
        }

        for (strategy, expected) in [
            (Some(CaptureStrategy::Hide), "unavailable"),
            (None, "unavailable"),
            (Some(CaptureStrategy::Native), "available"),
            (Some(CaptureStrategy::Reconstruct), "available"),
        ] {
            let mut config = ControlConfig::default();
            config.frame_tap.enabled = true;
            let control = start_control(
                config,
                Arc::new(FakeDesktop::new()),
                Arc::new(Hud(NoopOverlay::new(), strategy)),
                None,
                build_models(&Default::default()).unwrap(),
            )
            .await
            .unwrap();
            let status = control.status().await.unwrap().supervision.unwrap();
            assert!(status.hud_visible);
            assert_eq!(
                serde_json::json!(status)["frame_tap"],
                expected,
                "{strategy:?}"
            );
            let tap = control.connect_local(ConnectionScope::FrameTap).await;
            assert_eq!(
                tap.is_ok(),
                strategy != Some(CaptureStrategy::Hide),
                "{strategy:?}"
            );
            control.stop().await.unwrap();
        }
    }

    #[test]
    fn pre_send_loss_drops_queued_pixels_in_flight_credit_and_base() {
        use CheckResult::{Changed, Matched, Unavailable};
        let privacy = PrivacySettings {
            excluded_apps: vec!["private".into()],
        };
        for (capture, entry, coverage) in [
            (Unavailable, EntryState::Clear, Matched),
            (Changed, EntryState::Clear, Matched),
            (Matched, EntryState::Protected, Matched),
            (Matched, EntryState::UnknownFocus, Matched),
            (Matched, EntryState::Unavailable, Matched),
            (Matched, EntryState::Clear, Unavailable),
            (Matched, EntryState::Clear, Changed),
        ] {
            let budget = FrameBudget::default();
            let mut tap = sharing(budget.clone());
            base(&mut tap);
            tap.enqueue(frame(2, false), FrameView::Clean, clear())
                .unwrap();
            tap.next_record(&peer(), clear()).unwrap().unwrap();
            let queued = frame(3, false);
            let pixels = Arc::downgrade(&queued.payload);
            tap.enqueue(queued, FrameView::Clean, clear()).unwrap();
            let evidence = TapEvidence::check(SOURCE, capture, entry, &privacy, |source, apps| {
                assert_eq!(source, SOURCE);
                assert_eq!(apps, ["private"]);
                coverage
            });
            assert!(matches!(
                tap.next_record(&peer(), evidence),
                Err(TapError::Unavailable)
            ));
            assert_eq!(tap.state(), FrameTapState::Revoked);
            assert!(pixels.upgrade().is_none());
            assert_eq!(budget.used(), 0);
            assert_eq!(tap.frames.acknowledged_base(), None);
            assert!(
                tap.acknowledge(&peer(), FrameAck::Delivered(id(2)))
                    .is_err()
            );
            assert!(tap.subscribe(peer(), clear()).is_err());
            tap.enable();
            tap.subscribe(peer(), clear()).unwrap();
            assert_eq!(
                tap.enqueue(frame(4, true), FrameView::Clean, clear()),
                Err(TapError::Frame(FrameError::FullFrameRequired))
            );
        }
    }

    #[test]
    fn queued_repeat_is_rechecked_and_decorated_input_cannot_be_sent() {
        let mut tap = sharing(FrameBudget::default());
        base(&mut tap);
        tap.enqueue(frame(2, true), FrameView::Clean, clear())
            .unwrap();
        let denied = TapEvidence::check(
            SOURCE,
            CheckResult::Matched,
            EntryState::Clear,
            &PrivacySettings {
                excluded_apps: vec!["private".into()],
            },
            |_, _| CheckResult::Unavailable,
        );
        assert!(tap.next_record(&peer(), denied).is_err());
        assert!(tap.frames.mailbox().successor.is_none());
        assert!(tap.frames.acknowledged_base().is_none());
        let mut tap = sharing(FrameBudget::default());
        assert!(
            tap.enqueue(frame(1, false), FrameView::Decorated, clear())
                .is_err()
        );
        assert_eq!(tap.state(), FrameTapState::Revoked);
    }

    #[test]
    fn pause_review_stop_and_takeover_revoke_before_cleanup() {
        for state in [
            Some(SessionState::Paused),
            Some(SessionState::Reviewing),
            Some(SessionState::Terminated),
            None,
        ] {
            let mut tap = sharing(FrameBudget::default());
            base(&mut tap);
            tap.enqueue(frame(2, false), FrameView::Clean, clear())
                .unwrap();
            if let Some(state) = state {
                tap.on_session_state(state);
                tap.enable();
                assert!(tap.subscribe(peer(), clear()).is_err());
            } else {
                tap.revoke();
            }
            assert_eq!(tap.state(), FrameTapState::Revoked);
            assert!(tap.next_record(&peer(), clear()).is_err());
            assert!(tap.frames.mailbox().successor.is_none());
            assert!(tap.frames.acknowledged_base().is_none());
        }
    }
}
