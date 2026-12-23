use super::BudgetAction;
use crate::{
    config::{MemorySnapshot, MemoryStore},
    control::{
        DispatchDisposition, Effect, EvidenceRefs, RefusalCode, StepRef, VerificationDisposition,
    },
    models::brain::history::{AnchorKind, PinnedAnchors, SessionMemory},
};

pub struct Objective {
    pub turn_id: u64,
    pub text: String,
}

pub struct PinnedAnchor {
    pub kind: AnchorKind,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRecord {
    pub step: StepRef,
    pub effect: Effect,
    pub dispatch: Option<DispatchDisposition>,
    pub verification: Option<VerificationDisposition>,
    pub evidence: EvidenceRefs,
    pub refusal: Option<RefusalCode>,
}

impl TaskRecord {
    pub fn new(step: StepRef, effect: Effect) -> Self {
        Self {
            step,
            effect,
            dispatch: None,
            verification: None,
            evidence: EvidenceRefs::default(),
            refusal: None,
        }
    }

    // A later verification often carries only the post-action observation.
    fn retain_prior(&mut self, prior: &Self) {
        self.effect = prior.effect;
        self.dispatch = self.dispatch.or(prior.dispatch);
        self.verification = self.verification.or(prior.verification);
        self.refusal = self.refusal.or(prior.refusal);
        let new = &mut self.evidence;
        let old = prior.evidence;
        new.proposed_from = new.proposed_from.or(old.proposed_from);
        new.reviewed = new.reviewed.or(old.reviewed);
        new.rechecked = new.rechecked.or(old.rechecked);
        new.dispatched_against = new.dispatched_against.or(old.dispatched_against);
        new.observed_after = new.observed_after.or(old.observed_after);
        new.entry = new.entry.or(old.entry);
    }
}

/// Unresolved receipts remain with Owner outside this evictable context.
#[derive(Default)]
pub struct SessionContext {
    pub context_revision: u64,
    pub objective: Option<Objective>,
    pub pins: Vec<PinnedAnchor>,
    pub conversation: SessionMemory,
    pub tasks: Vec<TaskRecord>,
    pub memory: Option<MemorySnapshot>,
    pub local_evictions: u64,
    // Only replacements invalidate an installed prefix. Ordinary commits,
    // including local compaction, change context_revision alone.
    pub(super) prefix_revision: u64,
    last_committed_turn: Option<u64>,
    flush: Option<(usize, String)>,
}

impl SessionContext {
    pub const MAX_TASKS: usize = 64;

    pub fn set_objective(&mut self, turn_id: u64, text: impl Into<String>) {
        self.objective = Some(Objective {
            turn_id,
            text: text.into(),
        });
        self.context_revision += 1;
    }

    /// Settlement or cancellation of a superseded turn cannot retire its successor.
    pub fn retire_objective(&mut self, turn_id: u64) {
        if self
            .objective
            .as_ref()
            .is_some_and(|o| o.turn_id == turn_id)
        {
            self.objective = None;
            self.context_revision += 1;
        }
    }

    /// Record a projection only. Owner keeps any unresolved execution receipt
    /// independently until reconciliation, including after eviction or reset.
    pub fn record_task(&mut self, mut record: TaskRecord) {
        if let Some(prior) = self.tasks.iter_mut().find(|task| task.step == record.step) {
            record.retain_prior(prior);
            if *prior == record {
                return;
            }
            *prior = record;
        } else {
            if self.tasks.len() == Self::MAX_TASKS {
                self.tasks.remove(0);
            }
            self.tasks.push(record);
        }
        self.context_revision += 1;
    }

    pub fn pin(&mut self, kind: AnchorKind, text: impl Into<String>) -> Result<(), &'static str> {
        if self.pins.len() >= PinnedAnchors::MAX_ENTRIES {
            return Err("Replace an existing anchor");
        }
        let text = text.into();
        let used: usize = self.pins.iter().map(|pin| pin.text.chars().count()).sum();
        if text.trim().is_empty() || used + text.chars().count() > PinnedAnchors::MAX_CHARS {
            return Err("Expected nonempty text within the anchor budget");
        }
        self.pins.push(PinnedAnchor { kind, text });
        self.context_revision += 1;
        Ok(())
    }

    pub fn clear_pin(&mut self, index: usize) -> Result<(), &'static str> {
        if index >= self.pins.len() {
            return Err("Unknown anchor");
        }
        self.pins.remove(index);
        self.context_revision += 1;
        Ok(())
    }

    /// Install only the user's durable reference, independent of any drain.
    pub fn reload_memory(&mut self, memory: Option<MemorySnapshot>) -> Result<(), &'static str> {
        if memory
            .as_ref()
            .is_some_and(|m| m.text.chars().count() > MemoryStore::MAX_CHARS)
        {
            return Err("Memory exceeds the durable reference budget");
        }
        if self.memory != memory {
            self.memory = memory;
            self.context_revision += 1;
            self.prefix_revision = self.context_revision;
        }
        Ok(())
    }

    pub fn reset(&mut self) {
        *self = Self {
            memory: self.memory.take(),
            context_revision: self.context_revision + 1,
            prefix_revision: self.context_revision + 1,
            ..Self::default()
        };
    }

    /// Owner commits a complete, visible turn once. A microphone transcript
    /// for the same Owner-issued turn is not a second source of history.
    pub fn commit_turn(&mut self, turn_id: u64, user: &str, assistant: &str) -> BudgetAction {
        if self.last_committed_turn.is_some_and(|last| turn_id <= last)
            || (user.is_empty() && assistant.is_empty())
        {
            return BudgetAction::Keep;
        }
        let mut line = String::new();
        if !user.is_empty() {
            line.push_str("user: ");
            line.extend(user.chars().take(SessionMemory::MAX_CHARS));
        }
        if !assistant.is_empty() {
            if !line.is_empty() {
                line.push_str(" — ");
            }
            line.push_str("assistant: ");
            line.extend(assistant.chars().take(SessionMemory::MAX_CHARS));
        }
        let evicted = self.conversation.append(line).is_some();
        self.local_evictions += u64::from(evicted);
        self.last_committed_turn = Some(turn_id);
        self.context_revision += 1;
        BudgetAction::local(evicted)
    }

    /// Owner replaces its pending snapshot on every reload. Keep the first
    /// sequence for explicit replacements, but recognize the latest echo.
    pub fn begin_flush(&mut self) {
        let (_, snapshot) = self
            .flush
            .get_or_insert_with(|| (self.conversation.watermark(), String::new()));
        *snapshot = self.conversation.summary();
    }

    /// Apply the matching non-reset replacement once, after Owner drains.
    pub fn finish_flush(&mut self, summary: &str) {
        let Some((watermark, snapshot)) = self.flush.take() else {
            return;
        };
        // A memory-only reload echoes the fold from begin_flush. The live
        // records already include every retained commit, even after eviction.
        if summary.trim().is_empty()
            || summary == snapshot
            || summary == self.conversation.summary()
        {
            return;
        }
        let mut replacement = SessionMemory::from_summary(summary);
        // An explicit fold can include records at the same sequence positions.
        // Never infer their identity from matching text before the watermark.
        let end = replacement.watermark();
        let resume = if end > watermark
            && replacement.lines_since(watermark).eq(self
                .conversation
                .lines_since(watermark)
                .take(end - watermark))
        {
            end
        } else {
            watermark
        };
        for line in self.conversation.lines_since(resume) {
            replacement.append(line.to_owned());
        }
        self.conversation = replacement;
        self.context_revision += 1;
        self.prefix_revision = self.context_revision;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::MemoryRevision,
        control::{ExecutionEpoch, ProposalOrigin},
        desktop::ObservationRef,
    };

    fn step(proposal_id: u64) -> StepRef {
        StepRef {
            origin: ProposalOrigin {
                session_id: "local-session".into(),
                epoch: ExecutionEpoch(42),
                generation_id: 3,
                turn_id: 1,
            },
            proposal_id,
            step_index: 0,
        }
    }

    #[test]
    fn mixed_session_evicts_locally_without_losing_pins_or_step_outcomes() {
        let mut context = SessionContext::default();
        context.set_objective(1, "first");
        context
            .pin(AnchorKind::Constraint, "keep the draft")
            .unwrap();
        let observation = |id| ObservationRef {
            surface_id: 3,
            observation_id: std::num::NonZeroU64::new(id).unwrap(),
        };
        let mut dispatch = TaskRecord::new(step(1), Effect::DesktopInput);
        dispatch.dispatch = Some(DispatchDisposition::Partial);
        dispatch.evidence.dispatched_against = Some(observation(10));
        dispatch.refusal = Some(RefusalCode::StaleTarget);
        context.record_task(dispatch);
        for i in 1..=220 {
            if i == 110 {
                context.set_objective(i, "second");
                context.retire_objective(1);
                let mut verification = TaskRecord::new(step(1), Effect::DesktopInput);
                verification.verification = Some(VerificationDisposition::Contradicted);
                verification.evidence.observed_after = Some(observation(11));
                context.record_task(verification);
            }
            let (user, answer) = match i % 3 {
                0 => ("interrupted", ""),
                1 => ("next document", "found"),
                _ => ("", "continued"),
            };
            let action = context.commit_turn(i, user, &format!("{answer} {i}"));
            assert!(!action.requires_socket_rotation());
            assert!(context.conversation.summary().chars().count() <= 2_000);
        }
        assert!(context.local_evictions > 0);
        assert_eq!(context.pins[0].text, "keep the draft");
        assert_eq!(context.objective.as_ref().unwrap().text, "second");
        context.retire_objective(110);
        assert!(context.objective.is_none());
        assert_eq!(context.tasks.len(), 1);
        let task = &context.tasks[0];
        assert_eq!(task.dispatch, Some(DispatchDisposition::Partial));
        assert_eq!(
            task.verification,
            Some(VerificationDisposition::Contradicted)
        );
        assert_eq!(task.evidence.dispatched_against, Some(observation(10)));
        assert_eq!(task.evidence.observed_after, Some(observation(11)));
        assert_eq!(task.refusal, Some(RefusalCode::StaleTarget));
    }

    #[test]
    fn explicit_pins_and_step_history_have_separate_bounds() {
        let mut context = SessionContext::default();
        assert!(context.pin(AnchorKind::Fact, " ").is_err());
        for _ in 0..8 {
            context.pin(AnchorKind::Fact, "界".repeat(75)).unwrap();
        }
        assert!(context.pin(AnchorKind::Fact, "more").is_err());
        context.clear_pin(3).unwrap();
        assert!(context.pin(AnchorKind::Fact, "a".repeat(76)).is_err());
        context.pin(AnchorKind::Fact, "a").unwrap();
        assert!(context.pin(AnchorKind::Fact, "b").is_err());

        for i in 0..=SessionContext::MAX_TASKS {
            context.record_task(TaskRecord::new(step(i as u64), Effect::ReadOnly));
        }
        assert_eq!(context.tasks.len(), SessionContext::MAX_TASKS);
        assert_eq!(context.tasks[0].step, step(1));
        assert_eq!(context.pins.len(), 8);
    }

    #[test]
    fn memory_reload_during_drain_preserves_live_context_and_ignores_mic_repeats() {
        let mut context = SessionContext::default();
        let mut memory = MemorySnapshot {
            profile: Default::default(),
            revision: MemoryRevision(1),
            text: "old reference".into(),
        };
        context.reload_memory(Some(memory.clone())).unwrap();
        context.set_objective(7, "find documents");
        context.pin(AnchorKind::Fact, "shared folder").unwrap();
        context.commit_turn(6, "where", "here");
        context.begin_flush();
        context.commit_turn(7, "next", "");
        let revision = context.context_revision;
        context.commit_turn(7, "next", "");
        memory.text = "new reference".into();
        memory.revision = MemoryRevision(2);
        context.reload_memory(Some(memory.clone())).unwrap();
        context.finish_flush("");
        assert_eq!(context.context_revision, revision + 1);
        assert_eq!(context.memory.as_ref(), Some(&memory));
        assert_eq!(
            context.conversation.summary(),
            "user: where — assistant: here\nuser: next"
        );
        assert_eq!(context.objective.as_ref().unwrap().text, "find documents");
        assert_eq!(context.pins[0].text, "shared folder");
        context.begin_flush();
        context.reset();
        context.finish_flush("retired");
        assert_eq!(context.memory, Some(memory));
        assert!(context.objective.is_none() && context.pins.is_empty());
        assert!(context.conversation.summary().is_empty());
    }

    #[test]
    fn overlapping_flush_keeps_repeated_turns_once_each() {
        let mut context = SessionContext::default();
        context.commit_turn(1, "again", "");
        context.begin_flush();
        context.commit_turn(2, "again", "");
        context.begin_flush();
        let saved = context.conversation.summary();
        context.commit_turn(3, "later", "");
        let revision = context.context_revision;
        context.finish_flush(&saved);
        assert_eq!(
            context.conversation.summary(),
            "user: again\nuser: again\nuser: later"
        );
        assert_eq!(context.context_revision, revision);
    }

    #[test]
    fn a_repeated_request_across_the_watermark_is_a_distinct_turn() {
        for replacement in ["user: again", "user: again\nuser: again"] {
            let mut context = SessionContext::default();
            context.commit_turn(1, "again", "");
            context.begin_flush();
            context.commit_turn(2, "again", "");
            context.finish_flush(replacement);
            assert_eq!(context.conversation.summary(), "user: again\nuser: again");
        }
    }

    #[test]
    fn repeated_commit_after_eviction_survives_memory_reload() {
        let mut context = SessionContext::default();
        context.commit_turn(1, &"x".repeat(1_975), "");
        context.commit_turn(2, "again", "");
        context
            .reload_memory(Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(2),
                text: "updated".into(),
            }))
            .unwrap();
        context.begin_flush();
        let summary = context.conversation.summary();
        context.commit_turn(3, "again", "");
        assert_eq!(context.local_evictions, 1);
        context.finish_flush(&summary);
        assert_eq!(context.conversation.summary(), "user: again\nuser: again");
    }

    #[test]
    fn only_retained_late_turns_cross_eviction_during_drain() {
        let mut context = SessionContext::default();
        context.commit_turn(1, "old", "");
        context.begin_flush();
        context.commit_turn(2, &"界".repeat(2_000), "");
        context.commit_turn(3, "one", "");
        context.begin_flush();
        context.commit_turn(4, "two", "");
        context.finish_flush("summary");
        assert_eq!(
            context.conversation.summary(),
            "summary\nuser: one\nuser: two"
        );
    }

    #[test]
    fn drain_keeps_latest_fold_or_splices_only_the_missing_commits() {
        for (replacement, expected) in [
            ("", "user: old\nuser: one\nuser: two\nuser: two"),
            ("summary", "summary\nuser: one\nuser: two\nuser: two"),
            (
                "summary\nuser: one\nuser: two",
                "summary\nuser: one\nuser: two\nuser: two",
            ),
        ] {
            let mut context = SessionContext::default();
            context.commit_turn(1, "old", "");
            context.begin_flush();
            context.commit_turn(2, "one", "");
            context.commit_turn(3, "two", "");
            context.commit_turn(4, "two", "");
            context.finish_flush(replacement);
            context.finish_flush(replacement);
            assert_eq!(context.conversation.summary(), expected);
        }
    }
}
