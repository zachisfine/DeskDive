//! Bounded projections carry neither authority nor raster references.
use super::{BudgetAction, SessionContext};
use crate::{
    config::EpochSnapshot,
    control::{DispatchDisposition, Effect, ExecutionMode, RefusalCode, VerificationDisposition},
    models::{
        CapabilityRole,
        brain::history::{EpochId, PinnedAnchors, SessionMemory},
    },
};

/// Only the outcome crosses exchanges. StepRef includes execution lineage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskOutcome {
    pub effect: Effect,
    pub dispatch: Option<DispatchDisposition>,
    pub verification: Option<VerificationDisposition>,
    pub refusal: Option<RefusalCode>,
}

/// Refresh independently of the immutable prefix for a warm exchange.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LiveContext {
    pub objective: Option<String>,
    pub pins: PinnedAnchors,
    pub tasks: Vec<TaskOutcome>,
}

#[derive(Clone)]
pub struct ContextHandover {
    pub context_revision: u64,
    pub role: CapabilityRole,
    pub snapshot: EpochSnapshot,
    pub live: LiveContext,
}

/// HTTP exchange-local replay. Each entry holds a complete encoded turn in
/// provider order. Live input and screenshots never enter the committed part.
pub struct HttpProjection {
    prompt_epoch: EpochId,
    prefix_revision: u64,
    snapshot: EpochSnapshot,
    committed: Vec<Vec<u8>>,
    replay_bytes: usize,
    low_water: usize,
    high_water: usize,
}

impl HttpProjection {
    /// Check at a drained request boundary, before adding the live tail.
    pub fn prepare(&mut self, context: &SessionContext, mode: ExecutionMode) {
        if self.snapshot.execution_mode != mode || self.prefix_revision != context.prefix_revision {
            self.rebuild(context, mode);
        }
    }

    pub fn prompt_epoch(&self) -> EpochId {
        self.prompt_epoch
    }

    pub fn snapshot(&self) -> &EpochSnapshot {
        &self.snapshot
    }

    pub fn committed(&self) -> &[Vec<u8>] {
        &self.committed
    }

    /// Call after the Owner commits the turn. At high water the new fold
    /// already includes it, so no tool calls or outputs need replaying.
    pub fn append_turn(&mut self, context: &SessionContext, turn: Vec<u8>) {
        let bytes = self.replay_bytes + turn.len();
        if BudgetAction::per_request(bytes, self.high_water) == BudgetAction::RebuildPrompt {
            self.rebuild(context, self.snapshot.execution_mode);
        } else if !turn.is_empty() {
            self.committed.push(turn);
            self.replay_bytes = bytes;
        }
    }

    fn rebuild(&mut self, context: &SessionContext, mode: ExecutionMode) {
        self.prompt_epoch = EpochId(self.prompt_epoch.0 + 1);
        self.prefix_revision = context.prefix_revision;
        self.snapshot = context.http_snapshot(mode, self.low_water);
        self.committed.clear();
        self.replay_bytes = self.snapshot.summary.len();
    }
}

impl SessionContext {
    // Retain whole lines only. Replay bytes exclude static instructions,
    // durable reference data and the live tail.
    fn http_snapshot(&self, mode: ExecutionMode, low_water: usize) -> EpochSnapshot {
        let mut snapshot = self.snapshot(CapabilityRole::Brain, mode);
        let mut tail = snapshot.summary.as_str();
        while tail.len() > low_water {
            tail = tail.split_once('\n').map_or("", |(_, rest)| rest);
        }
        let remove = snapshot.summary.len() - tail.len();
        snapshot.summary.drain(..remove);
        snapshot
    }

    pub fn http_projection(
        &self,
        mode: ExecutionMode,
        low_water: usize,
        high_water: usize,
    ) -> Result<HttpProjection, &'static str> {
        if low_water >= high_water {
            return Err("HTTP replay low water must be below high water");
        }
        let snapshot = self.http_snapshot(mode, low_water);
        Ok(HttpProjection {
            prompt_epoch: EpochId(1),
            prefix_revision: self.prefix_revision,
            replay_bytes: snapshot.summary.len(),
            snapshot,
            committed: Vec::new(),
            low_water,
            high_water,
        })
    }

    pub fn decider_projection(&self) -> &[String] {
        self.conversation.recent_lines()
    }

    /// A warm interactive exchange and the HTTP live tail need no tool replay.
    pub fn interactive_projection(&self) -> LiveContext {
        let mut pins = PinnedAnchors::default();
        for pin in &self.pins {
            if pins.pin(pin.kind, &pin.text).is_err() {
                break;
            }
        }
        let tasks = &self.tasks[self.tasks.len().saturating_sub(SessionMemory::FOLD_EVENTS)..];
        LiveContext {
            objective: self
                .objective
                .as_ref()
                .map(|o| o.text.chars().take(SessionMemory::MAX_CHARS).collect()),
            pins,
            tasks: tasks
                .iter()
                .map(|task| TaskOutcome {
                    effect: task.effect,
                    dispatch: task.dispatch,
                    verification: task.verification,
                    refusal: task.refusal,
                })
                .collect(),
        }
    }

    fn snapshot(&self, role: CapabilityRole, execution_mode: ExecutionMode) -> EpochSnapshot {
        let mut snapshot = EpochSnapshot {
            execution_mode,
            anchors: Default::default(),
            summary: String::new(),
            memory: None,
        };
        match role {
            CapabilityRole::Brain => {
                snapshot.summary = self.conversation.summary();
                snapshot.memory = self.memory.clone();
            }
            CapabilityRole::Decide => snapshot.summary = self.decider_projection().join("\n"),
            CapabilityRole::Speech | CapabilityRole::Motor | CapabilityRole::Verify => {}
        }
        snapshot
    }

    pub fn handover(&self, role: CapabilityRole, execution_mode: ExecutionMode) -> ContextHandover {
        ContextHandover {
            context_revision: self.context_revision,
            role,
            snapshot: self.snapshot(role, execution_mode),
            live: if role == CapabilityRole::Brain {
                self.interactive_projection()
            } else {
                LiveContext::default()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{MemoryRevision, MemorySnapshot},
        context::TaskRecord,
        control::{ExecutionEpoch, ProposalOrigin, StepRef},
        desktop::ObservationRef,
        models::brain::history::AnchorKind,
    };

    #[test]
    fn http_prefix_and_ordered_turns_are_immutable_until_a_lower_replay_is_installed() {
        let mut context = SessionContext::default();
        context.commit_turn(1, "seed", "");
        context.pin(AnchorKind::Constraint, "stay local").unwrap();
        context.set_objective(2, "find files");
        let mut http = context
            .http_projection(ExecutionMode::Standard, 16, 80)
            .unwrap();
        let epoch = http.prompt_epoch();
        let prefix = http.snapshot().reference_prefix();
        assert_eq!(prefix, r#"Session history: "user: seed""#);

        let first = br#"["call-b","call-a","result-b","result-a"]"#.to_vec();
        context.commit_turn(2, "find", "two");
        http.append_turn(&context, first.clone());
        context.retire_objective(2);
        context.clear_pin(0).unwrap();
        context.commit_turn(3, "next", "one");
        http.append_turn(&context, b"second".to_vec());
        assert_eq!(http.prompt_epoch(), epoch);
        assert_eq!(
            http.snapshot().reference_prefix().as_bytes(),
            prefix.as_bytes()
        );
        assert_eq!(http.committed(), &[first, b"second".to_vec()]);

        context.commit_turn(4, "latest", "");
        http.append_turn(&context, vec![b'x'; 80]);
        assert_eq!(http.prompt_epoch().0, epoch.0 + 1);
        assert!(http.committed().is_empty());
        assert_eq!(http.snapshot().summary, "user: latest");
        assert_eq!(context.conversation.recent_lines().len(), 4);
    }

    #[test]
    fn http_rebuilds_on_memory_mode_and_replacement_but_not_local_eviction() {
        let mut context = SessionContext::default();
        let mut http = context
            .http_projection(ExecutionMode::Standard, 2_000, 4_000)
            .unwrap();
        let first = http.prompt_epoch().0;
        context.commit_turn(1, &"界".repeat(1_100), "");
        context.commit_turn(2, &"a".repeat(1_000), "");
        assert!(context.local_evictions > 0);
        http.prepare(&context, ExecutionMode::Standard);
        assert_eq!(http.prompt_epoch().0, first);
        context
            .reload_memory(Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(1),
                text: "reference".into(),
            }))
            .unwrap();
        http.prepare(&context, ExecutionMode::Standard);
        http.prepare(&context, ExecutionMode::Standard);
        assert_eq!(http.prompt_epoch().0, first + 1);
        assert!(http.snapshot().reference_prefix().contains("reference"));
        http.prepare(&context, ExecutionMode::Guide);
        assert_eq!(http.prompt_epoch().0, first + 2);
        context.begin_flush();
        context.finish_flush("replaced");
        http.prepare(&context, ExecutionMode::Guide);
        assert_eq!(http.prompt_epoch().0, first + 3);
        assert_eq!(http.snapshot().summary, "replaced");
        context.reset();
        http.prepare(&context, ExecutionMode::Guide);
        assert_eq!(http.prompt_epoch().0, first + 4);
        assert!(http.snapshot().summary.is_empty());
    }

    #[test]
    fn decider_sees_only_recent_lines_and_other_roles_get_no_conversation() {
        let mut context = SessionContext::default();
        context
            .reload_memory(Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(1),
                text: "private memory".into(),
            }))
            .unwrap();
        context.pin(AnchorKind::Objective, "pinned").unwrap();
        for id in 1..=11 {
            context.commit_turn(id, &id.to_string(), "");
        }
        let decider = context.handover(CapabilityRole::Decide, ExecutionMode::Guide);
        let lines = context.decider_projection();
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0], "user: 4");
        assert_eq!(decider.snapshot.summary, lines.join("\n"));
        assert!(decider.snapshot.memory.is_none());
        assert!(decider.live == LiveContext::default());
        for role in [
            CapabilityRole::Motor,
            CapabilityRole::Verify,
            CapabilityRole::Speech,
        ] {
            let projection = context.handover(role, ExecutionMode::Guide);
            assert!(projection.snapshot.reference_prefix().is_empty());
            assert!(projection.live == LiveContext::default());
        }
    }

    #[test]
    fn handover_projects_outcomes_without_lineage_payload_or_executable_evidence() {
        let mut context = SessionContext::default();
        context.set_objective(20, "current objective");
        context.pin(AnchorKind::Fact, "explicit pin").unwrap();
        context.commit_turn(19, "visible", "");
        let step = StepRef {
            origin: ProposalOrigin {
                session_id: "private session".into(),
                epoch: ExecutionEpoch(912),
                generation_id: 7,
                turn_id: 19,
            },
            proposal_id: 8,
            step_index: 1,
        };
        let mut task = TaskRecord::new(step, Effect::ExternalInput);
        task.dispatch = Some(DispatchDisposition::Uncertain);
        task.evidence.proposed_from = Some(ObservationRef {
            surface_id: 5,
            observation_id: 98765.try_into().unwrap(),
        });
        context.record_task(task);

        // Exhaustive destructuring guards the handover's field allowlist.
        let ContextHandover {
            context_revision,
            role,
            snapshot,
            live,
        } = context.handover(CapabilityRole::Brain, ExecutionMode::Guide);
        assert_eq!(context_revision, context.context_revision);
        assert_eq!(role, CapabilityRole::Brain);
        let EpochSnapshot {
            execution_mode,
            anchors,
            summary,
            memory,
        } = snapshot;
        assert_eq!(execution_mode, ExecutionMode::Guide);
        assert!(anchors.entries().is_empty() && memory.is_none());
        assert_eq!(summary, "user: visible");
        let LiveContext {
            objective,
            pins,
            tasks,
        } = live;
        assert_eq!(objective.as_deref(), Some("current objective"));
        assert_eq!(pins.entries(), &[(AnchorKind::Fact, "explicit pin".into())]);
        assert_eq!(
            tasks,
            [TaskOutcome {
                effect: Effect::ExternalInput,
                dispatch: Some(DispatchDisposition::Uncertain),
                verification: None,
                refusal: None,
            }]
        );
    }
}
