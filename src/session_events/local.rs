//! Owner-restricted, read-only cursor access to the bounded stream.
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use super::{projection::PauseBracket, *};
use crate::config::SessionEventSettings;

pub const MAX_RECORDS: usize = 1024;
pub const MAX_BYTES: usize = 1024 * 1024;

struct Ring {
    records: VecDeque<SessionEvent>,
    bytes: usize,
    evicted: u64,
}

impl Ring {
    fn new() -> Self {
        let records = VecDeque::with_capacity(MAX_RECORDS);
        Self {
            bytes: records.capacity() * size_of::<SessionEvent>(),
            records,
            evicted: 0,
        }
    }
}

impl SessionEvent {
    fn heap_bytes(&self) -> usize {
        self.session_id.capacity()
            + self
                .fact
                .origins()
                .map(|o| o.session_id.capacity())
                .sum::<usize>()
    }
}

struct Shared {
    instance_id: Uuid,
    session_id: String,
    started: Instant,
    latest: AtomicU64,
    ring: Mutex<Ring>,
}

impl Shared {
    fn stamp(&self, sequence: u64) -> EventStamp {
        EventStamp {
            schema: SCHEMA,
            instance_id: self.instance_id,
            sequence,
            mono_us: self.started.elapsed().as_micros() as u64,
        }
    }
}

/// Only the Owner keeps the writer. Hand out readers to local IPC workers.
#[derive(Default)]
pub struct LocalSessionEvents {
    reader: EventReader,
    protected: bool,
    pause: Option<PauseBracket>,
}

#[derive(Clone, Default)]
pub struct EventReader(Option<Arc<Shared>>);

impl LocalSessionEvents {
    pub fn new(settings: &SessionEventSettings, instance_id: Uuid, session_id: String) -> Self {
        let shared = settings.enabled.then(|| {
            Arc::new(Shared {
                instance_id,
                session_id,
                started: Instant::now(),
                latest: AtomicU64::new(0),
                ring: Mutex::new(Ring::new()),
            })
        });
        Self {
            reader: EventReader(shared),
            ..Self::default()
        }
    }

    pub fn reader(&self) -> EventReader {
        self.reader.clone()
    }

    pub fn set_protected_input(&mut self, protected: bool) {
        self.protected = protected;
    }

    /// Report the current Owner epoch (after a revocation). Publish only clean
    /// foreground captures as ObservationPublished. A reset starts a new stream.
    /// A busy reader costs one sequence number and never stalls the Owner.
    pub fn emit(&mut self, epoch: ExecutionEpoch, fact: SessionFact) {
        let Some(shared) = &self.reader.0 else { return };
        if !fact.permitted(self.protected)
            || fact.origins().any(|o| o.session_id != shared.session_id)
        {
            return;
        }
        // An unmatched or duplicate Resume must not evict a real record.
        if let SessionFact::SessionResumed { pause_id, .. } = &fact
            && !self
                .pause
                .as_mut()
                .is_some_and(|p| p.resume(epoch, *pause_id))
        {
            return;
        }
        let Some(sequence) = shared.latest.load(Ordering::Relaxed).checked_add(1) else {
            return;
        };
        let Ok(mut ring) = shared.ring.try_lock() else {
            self.pause = None;
            shared.latest.store(sequence, Ordering::Release);
            return;
        };
        let mut event = SessionEvent {
            stamp: shared.stamp(sequence),
            session_id: shared.session_id.clone(),
            fact,
        };
        let bytes = event.heap_bytes();
        if bytes > MAX_BYTES - ring.records.capacity() * size_of::<SessionEvent>() {
            self.pause = None;
            shared.latest.store(sequence, Ordering::Release);
            return;
        }
        while ring.records.len() == MAX_RECORDS || ring.bytes + bytes > MAX_BYTES {
            let old = ring.records.pop_front().unwrap();
            ring.bytes -= old.heap_bytes();
            ring.evicted = old.stamp.sequence;
        }
        PauseBracket::project(
            &mut self.pause,
            epoch,
            sequence,
            ring.evicted,
            &mut event.fact,
        );
        ring.records.push_back(event);
        ring.bytes += bytes;
        shared.latest.store(sequence, Ordering::Release);
    }
}

impl SessionEventStream for EventReader {
    fn read_after(&self, mut sequence: u64) -> Vec<SessionEvent> {
        let Some(shared) = &self.0 else {
            return Vec::new();
        };
        let ring = shared.ring.lock().unwrap_or_else(|e| e.into_inner());
        let latest = shared.latest.load(Ordering::Acquire);
        let gap = |first_missing, stamp: EventStamp| SessionEvent {
            stamp,
            session_id: shared.session_id.clone(),
            fact: SessionFact::Gap(GapFact {
                first_missing,
                last_missing: stamp.sequence,
            }),
        };
        let mut events = Vec::new();
        for record in &ring.records {
            let next = record.stamp.sequence;
            if next <= sequence {
                continue;
            }
            if next > sequence + 1 {
                events.push(gap(
                    sequence + 1,
                    EventStamp {
                        sequence: next - 1,
                        ..record.stamp
                    },
                ));
            }
            events.push(record.clone());
            sequence = next;
        }
        // A final lost event is visible even if the Owner never emits again.
        if sequence < latest {
            events.push(gap(sequence + 1, shared.stamp(latest)));
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::{InterventionOrigin, SupersessionReason},
        models::{ConnectionId, FrameRecipient, FrameView, brain::history::EpochId},
        surface::frame::FrameSequence,
    };

    const EPOCH: ExecutionEpoch = ExecutionEpoch(8);
    const ID: PauseId = PauseId(9);
    const REVOKED: SessionFact = SessionFact::AuthorityRevoked { epoch: EPOCH };
    const RESUMED: SessionFact = SessionFact::SessionResumed {
        pause_id: ID,
        resume_observation: None,
    };

    fn enabled() -> LocalSessionEvents {
        LocalSessionEvents::new(
            &SessionEventSettings { enabled: true },
            Uuid::nil(),
            "s".into(),
        )
    }

    fn origin() -> ProposalOrigin {
        ProposalOrigin {
            session_id: "s".into(),
            epoch: EPOCH,
            generation_id: 3,
            turn_id: 1,
        }
    }

    fn observation(id: u64) -> ObservationRef {
        ObservationRef {
            surface_id: 2,
            observation_id: id.try_into().unwrap(),
        }
    }

    fn published(id: u64, after_resume_of: Option<PauseId>) -> SessionFact {
        SessionFact::ObservationPublished {
            observation: observation(id),
            after_resume_of,
        }
    }

    fn pause() -> SessionFact {
        SessionFact::Intervention {
            kind: InterventionKind::Paused {
                pause_id: ID,
                origin: InterventionOrigin::PhysicalTakeover,
            },
            interrupted_origin: Some(origin()),
            prior_observation: Some(observation(884)),
        }
    }

    #[test]
    fn turn_and_step_facts_keep_typed_provenance_and_exclude_decorated_views() {
        use SessionFact::*;
        let mut writer = enabled();
        let step = StepRef {
            origin: origin(),
            proposal_id: 4,
            step_index: 1,
        };
        let evidence = EvidenceRefs {
            proposed_from: Some(observation(884)),
            ..Default::default()
        };
        let delivery = FrameDelivery {
            recipient: FrameRecipient::Client(crate::host::ClientId(Uuid::nil())),
            frame: FrameSequence {
                stream_generation: 1,
                sequence: u64::MAX,
            },
            source: observation(884),
            view: FrameView::Clean,
            acknowledged_baseline: None,
        };
        let view_id = ViewId(8);
        let facts = [
            TurnOpened {
                origin: origin(),
                binding: SurfaceBindingRef {
                    surface_id: 2,
                    binding_generation: 1,
                },
            },
            ViewDelivered { view_id, delivery },
            ActionProposed {
                step: step.clone(),
                effect: Effect::DesktopInput,
                evidence,
            },
            PolicyEvaluated {
                step: step.clone(),
                decision: PolicyDecision::RequireReview,
                policy_revision: 5,
            },
            ReviewSettled {
                step: step.clone(),
                review_id: 7,
                disposition: ReviewDisposition::Accepted,
                evidence,
            },
            VerificationSettled {
                step,
                disposition: VerificationDisposition::Uncertain,
                evidence,
            },
            TurnClosed {
                origin: origin(),
                outcome: CommandOutcome::AppliedUnverified,
            },
        ];
        writer.emit(
            EPOCH,
            ViewDelivered {
                view_id,
                delivery: FrameDelivery {
                    view: FrameView::Decorated,
                    ..delivery
                },
            },
        );
        for fact in &facts {
            writer.emit(EPOCH, fact.clone());
        }
        let batch = writer.reader().read_after(0);
        assert!(batch.iter().map(|e| &e.fact).eq(&facts));
        let json = serde_json::to_value(&batch).unwrap();
        assert_eq!(
            json[1]["fact"]["view_delivered"]["delivery"]["frame"]["sequence"],
            u64::MAX.to_string()
        );
        assert_eq!(
            serde_json::from_value::<Vec<SessionEvent>>(json).unwrap(),
            batch
        );
    }

    #[test]
    fn off_by_default_and_cursor_reports_only_the_missed_prefix() {
        let mut off = LocalSessionEvents::default();
        off.emit(EPOCH, REVOKED);
        assert!(off.reader().read_after(0).is_empty());

        let mut events = enabled();
        for _ in 0..MAX_RECORDS + 7 {
            events.emit(EPOCH, REVOKED);
        }
        events.emit(EPOCH, RESUMED);
        let reader = events.reader();
        let batch = reader.read_after(3);
        assert_eq!(batch.len(), MAX_RECORDS + 1);
        assert_eq!(
            batch[0].fact,
            SessionFact::Gap(GapFact {
                first_missing: 4,
                last_missing: 7
            })
        );
        assert_eq!(batch[0].stamp.sequence, 7);
        assert_eq!(reader.read_after(7), batch[1..]);
        assert!(reader.read_after(u64::MAX).is_empty());
        let gap = serde_json::to_value(&batch[0]).unwrap();
        assert_eq!(gap["fact"]["gap"]["first_missing"], "4");
        assert_eq!(gap["fact"]["gap"]["last_missing"], "7");
        assert_eq!(
            serde_json::to_value(&batch[1]).unwrap()["fact"]["authority_revoked"]["epoch"],
            "8"
        );
    }

    #[test]
    fn byte_limit_evicts_before_count_limit() {
        let mut events = LocalSessionEvents::new(
            &SessionEventSettings { enabled: true },
            Uuid::nil(),
            "a".repeat(4096),
        );
        for _ in 0..300 {
            events.emit(EPOCH, REVOKED);
        }
        let reader = events.reader();
        let batch = reader.read_after(0);
        assert!(matches!(batch[0].fact, SessionFact::Gap(_)));
        assert_eq!(batch.last().unwrap().stamp.sequence, 300);
        let ring = reader.0.as_ref().unwrap().ring.lock().unwrap();
        assert!(ring.bytes <= MAX_BYTES);
        assert!(ring.bytes + 4096 > MAX_BYTES);
    }

    #[test]
    fn busy_reader_cannot_block_release_or_hide_trailing_loss() {
        let mut events = enabled();
        let reader = events.reader();
        events.emit(EPOCH, pause());
        events.emit(EPOCH, RESUMED);
        let busy = reader.0.as_ref().unwrap().ring.lock().unwrap();
        events.emit(EPOCH, REVOKED);
        events.emit(EPOCH, REVOKED);
        drop(busy);
        let gap = SessionFact::Gap(GapFact {
            first_missing: 3,
            last_missing: 4,
        });
        assert_eq!(reader.read_after(2)[0].fact, gap);
        events.emit(EPOCH, published(885, Some(ID)));
        let batch = reader.read_after(2);
        assert_eq!(batch[0].fact, gap);
        assert_eq!(batch[1].fact, published(885, None));
        assert!(reader.read_after(5).is_empty());
    }

    #[test]
    fn explicit_resume_tags_only_the_first_eligible_capture_across_reconnect() {
        let mut events = enabled();
        let reconnect = SessionFact::ExchangeBound {
            origin: origin(),
            exchange: ExchangeRef {
                connection_id: ConnectionId(2),
                prompt_epoch: EpochId(3),
                stream_turn: 1,
                exchange_id: 4,
            },
        };
        events.emit(EPOCH, pause());
        events.emit(EPOCH, reconnect.clone());
        events.emit(EPOCH, RESUMED);
        events.emit(EPOCH, reconnect);
        events.set_protected_input(true);
        events.emit(EPOCH, published(885, None));
        events.set_protected_input(false);
        events.emit(EPOCH, published(884, None));
        events.emit(EPOCH, published(885, None));
        events.emit(EPOCH, published(886, None));
        let batch = events.reader().read_after(0);
        assert_eq!(batch[0].fact, pause());
        assert_eq!(batch[2].fact, RESUMED);
        assert_eq!(batch[4].fact, published(884, None));
        assert_eq!(batch[5].fact, published(885, Some(ID)));
        assert_eq!(batch[6].fact, published(886, None));
    }

    #[test]
    fn supersession_and_epoch_changes_leave_brackets_incomplete() {
        let mut events = enabled();
        events.emit(EPOCH, pause());
        events.emit(EPOCH, RESUMED);
        events.emit(
            EPOCH,
            SessionFact::Intervention {
                kind: InterventionKind::Superseded {
                    reason: SupersessionReason::SceneInvalidated,
                    retired_origin: origin(),
                },
                interrupted_origin: Some(origin()),
                prior_observation: None,
            },
        );
        events.emit(EPOCH, RESUMED);
        events.emit(EPOCH, published(885, Some(ID)));
        let batch = events.reader().read_after(2);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[1].fact, published(885, None));

        events.emit(EPOCH, pause());
        events.emit(EPOCH, RESUMED);
        events.emit(ExecutionEpoch(9), published(886, None));
        assert_eq!(events.reader().read_after(6)[0].fact, published(886, None));
    }
}
