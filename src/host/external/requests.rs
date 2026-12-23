use std::{collections::VecDeque, io};

use super::*;
use crate::control::{Action, ActionBlockStep};

pub const MAX_REQUEST_RECORDS: usize = 128;
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

struct Entry {
    client: ClientId,
    turn: Option<u64>,
    record: RequestRecord,
    bytes: usize,
}

// Compact wire encodings can undercount arrays of short strings. Charge the
// backing slots too, especially for chords and annotation batches.
fn slots(canonical: &CanonicalMutation, state: &RequestState) -> usize {
    let action = match canonical {
        CanonicalMutation::Act(ActRequest {
            action: ExternalAction::Update(update),
            ..
        }) => match update {
            Update::Ready(Action::Key { chord }) => size_of_val(chord.as_slice()),
            Update::Block(block) => {
                size_of_val(block.steps())
                    + block
                        .steps()
                        .iter()
                        .map(|step| match step {
                            ActionBlockStep::PressKey { chord } => size_of_val(chord.as_slice()),
                            _ => 0,
                        })
                        .sum::<usize>()
            }
            Update::SceneDelta { changes, .. } => size_of_val(changes.as_slice()),
            _ => 0,
        },
        CanonicalMutation::Annotate(a) => size_of_val(a.changes.as_slice()),
        _ => 0,
    };
    let reply = match state {
        RequestState::Submitted(reply) => {
            size_of::<SubmitReply>()
                + reply
                    .observation
                    .as_ref()
                    .map_or(0, |o| size_of_val(o.monitors.as_slice()))
        }
        _ => 0,
    };
    size_of::<Entry>() + action + reply
}

/// Count named MessagePack bytes without allocating a second copy of an image
/// or text payload. Serialization is only for budgeting, never for identity.
fn size(canonical: &CanonicalMutation, state: &RequestState) -> Option<usize> {
    struct Count(usize);
    impl io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            if self.0 > MAX_REQUEST_BYTES {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(slots(canonical, state));
    rmp_serde::encode::write_named(&mut count, &(canonical, state)).ok()?;
    Some(count.0)
}

#[derive(Default)]
pub(super) struct Requests(VecDeque<Entry>);

impl Requests {
    fn index(&self, client: ClientId, id: RequestId) -> Option<usize> {
        self.0
            .iter()
            .position(|e| e.client == client && e.record.request_id == id)
    }

    pub fn find(&self, client: ClientId, id: RequestId) -> Option<&RequestRecord> {
        self.index(client, id).map(|i| &self.0[i].record)
    }

    pub fn remove_client(&mut self, client: ClientId) {
        self.0.retain(|e| e.client != client);
    }

    pub fn forget(&mut self, client: ClientId, id: RequestId) {
        if let Some(i) = self.index(client, id) {
            self.0.remove(i);
        }
    }

    fn retain(&mut self, entry: Entry) {
        let mut bytes = self.0.iter().map(|e| e.bytes).sum::<usize>() + entry.bytes;
        while self.0.len() >= MAX_REQUEST_RECORDS || bytes > MAX_REQUEST_BYTES {
            bytes -= self.0.pop_front().unwrap().bytes;
        }
        self.0.push_back(entry);
    }

    /// A missing ID at or below the high watermark is permanently retired,
    /// including skipped IDs and entries erased on a protection decision.
    pub fn reserve(
        &mut self,
        client: ClientId,
        watermark: &mut Option<RequestId>,
        turn: Option<u64>,
        id: RequestId,
        canonical: &CanonicalMutation,
    ) -> Result<Option<RequestState>, HostError> {
        if let Some(i) = self.index(client, id) {
            let entry = &self.0[i];
            let state = if entry.turn == turn && entry.record.canonical == *canonical {
                entry.record.state.clone()
            } else {
                RequestState::Refused(RefusalCode::IdempotencyConflict)
            };
            return Ok(Some(state));
        }
        if watermark.is_some_and(|last| id.0 <= last.0) {
            return Ok(Some(RequestState::Refused(RefusalCode::ResultUnavailable)));
        }
        let bytes = size(canonical, &RequestState::Pending)
            .ok_or_else(|| HostError::Invalid("mutation exceeds request budget".into()))?;
        let record = RequestRecord {
            request_id: id,
            canonical: canonical.clone(),
            state: RequestState::Pending,
        };
        *watermark = Some(id);
        self.retain(Entry {
            client,
            turn,
            record,
            bytes,
        });
        Ok(None)
    }

    pub fn settle(&mut self, client: ClientId, id: RequestId, state: RequestState) {
        let Some(i) = self.index(client, id) else {
            // A late settlement must never resurrect an evicted key.
            return;
        };
        let current = &self.0[i].record.state;
        if !matches!(current, RequestState::Pending | RequestState::InFlight(_))
            && !matches!(current, RequestState::Submitted(reply)
                if matches!(reply.outcome, crate::host::SubmissionOutcome::Reviewing(_)))
        {
            return;
        }
        let mut entry = self.0.remove(i).unwrap();
        entry.record.state = state;
        if let Some(bytes) = size(&entry.record.canonical, &entry.record.state) {
            entry.bytes = bytes;
            self.retain(entry);
        }
    }
}
