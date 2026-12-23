//! One Owner-issued step survives admission, review, dispatch and verification.
use std::sync::{Mutex, OnceLock};

use super::{
    policy::{BoundDecision, PolicyAction, PolicyGate, PolicyRequest, PolicyState},
    work::Work,
    *,
};
use crate::desktop::{
    CheckResult, EntryEvidence, EntryReason, EntrySource, EntryState, InterventionSource,
    ObservationRef, SurfaceEvidence, TargetBinding, TextEntryEvidence, WindowGeometry,
    WindowIdentity,
};

pub(super) const EXTERNAL_EVIDENCE_MAX_AGE: Duration = Duration::from_millis(250);

pub(super) struct Policy {
    pub gate: PolicyGate,
    state: Mutex<PolicyState>,
    source: EntrySource,
    started: Instant,
}

impl Policy {
    pub fn new(config: &ControlConfig, desktop: &dyn DesktopBackend) -> Self {
        let source = match desktop.capabilities().intervention.map(|c| c.source) {
            Some(InterventionSource::QuartzEventTap) => EntrySource::Ax,
            Some(InterventionSource::Win32LowLevelHook) => EntrySource::Uia,
            _ if cfg!(target_os = "macos") => EntrySource::Ax,
            _ if cfg!(windows) => EntrySource::Uia,
            _ => EntrySource::AtSpi,
        };
        Self {
            gate: PolicyGate {
                settings: config.policy.clone(),
                revision: 1,
            },
            state: Mutex::new(PolicyState::for_desktop(config.unknown_text_focus, source)),
            source,
            started: Instant::now(),
        }
    }

    pub fn requires_clear(&self) -> bool {
        self.source == EntrySource::Ax || self.gate.settings.require_verified_non_protected_entry
    }

    fn entry(&self, value: &TextEntryEvidence, window: Option<WindowIdentity>) -> EntryEvidence {
        let (state, reason) = match value {
            TextEntryEvidence::Unavailable => {
                (EntryState::Unavailable, Some(EntryReason::Unsupported))
            }
            TextEntryEvidence::Protected => (EntryState::Protected, None),
            TextEntryEvidence::Clear => (EntryState::Clear, None),
            TextEntryEvidence::UnknownFocus { .. } => {
                (EntryState::UnknownFocus, Some(EntryReason::NoValue))
            }
        };
        EntryEvidence {
            window: TextEntryEvidence::sampled_window(window),
            sample: EntryEvidenceRef {
                source: self.source,
                state,
                reason,
                sampled_mono_us: self.started.elapsed().as_micros() as u64,
            },
        }
    }

    pub fn check_entry(
        &self,
        a: &Attempt,
        live: &TextEntryEvidence,
        original: &TextEntryEvidence,
    ) -> Result<(), ReviewRejection> {
        let Some(bound) = a.bound.get() else {
            return Err(ReviewRejection::EntryBlocked);
        };
        let mut request = bound.request().clone();
        request.entry = Some(self.entry(live, request.target.evidence.foreground.clone()));
        let result = self
            .gate
            .recheck(&mut self.state.lock().unwrap(), bound, &request);
        match result {
            Err(code @ (RefusalCode::ProtectedEntry | RefusalCode::EntryEvidenceRequired)) => {
                a.refuse(code);
                Err(ReviewRejection::EntryBlocked)
            }
            _ if live != original => Err(ReviewRejection::FocusChanged),
            Ok(PolicyDecision::Pass | PolicyDecision::RequireReview { .. }) => Ok(()),
            _ => Err(ReviewRejection::EntryBlocked),
        }
    }
}

pub(super) struct Progress {
    pub evidence: EvidenceRefs,
    pub dispatch: DispatchDisposition,
    pub decision: Option<PolicyDecision>,
    pub defer_proposal: bool,
    pub refusal: Option<RefusalCode>,
    pub received: Option<bool>,
    pub application: Option<crate::surface::ApplicationDisposition>,
    pub held: Option<HeldInputs>,
}

pub(super) struct Attempt {
    pub step: StepRef,
    pub effect: Effect,
    pub deadline: Instant,
    pub progress: Mutex<Progress>,
    pub bound: OnceLock<BoundDecision>,
    pub resolved: OnceLock<ResolvedAction>,
    pub semantic: Option<Arc<work::SemanticBinding>>,
    pub hold: Option<HoldSpec>,
    pub dispatch: OnceLock<crate::surface::external::Dispatch>,
    pub release: tokio_util::sync::CancellationToken,
    pub phase: Mutex<HoldState>,
    pub reconciled: tokio::sync::Notify,
}

impl Attempt {
    pub fn new(step: StepRef, effect: Effect, evidence: EvidenceRefs, deadline: Instant) -> Self {
        Self {
            step,
            effect,
            deadline,
            hold: None,
            dispatch: OnceLock::new(),
            release: Default::default(),
            phase: Mutex::new(HoldState::Free),
            reconciled: Default::default(),
            bound: OnceLock::new(),
            resolved: OnceLock::new(),
            semantic: None,
            progress: Mutex::new(Progress {
                evidence,
                dispatch: DispatchDisposition::NotDispatched,
                decision: None,
                defer_proposal: false,
                refusal: None,
                received: None,
                application: None,
                held: None,
            }),
        }
    }

    pub fn refuse(&self, code: RefusalCode) -> ControlError {
        let mut p = self.progress.lock().unwrap();
        let code = *p.refusal.get_or_insert(code);
        if p.dispatch == DispatchDisposition::Dispatched {
            p.dispatch = DispatchDisposition::Partial;
        }
        ControlError::InvalidRequest(code.label().into())
    }

    pub fn mark(&self, id: u64, dispatch: DispatchDisposition) {
        let mut p = self.progress.lock().unwrap();
        if !matches!(
            dispatch,
            DispatchDisposition::AlreadySatisfied | DispatchDisposition::NotDispatched
        ) {
            p.evidence.dispatched_against = self.bound.get().and_then(|b| {
                Some(ObservationRef {
                    surface_id: b.request().target.observation.surface_id,
                    observation_id: id.try_into().ok()?,
                })
            });
        }
        p.dispatch = dispatch;
    }
}

impl RefusalCode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::ConfirmationUnavailable => crate::ui_copy::ERR_REVIEW_UNAVAILABLE,
            Self::PolicyDenied => "policy_denied",
            Self::PolicyUnavailable => "policy_unavailable",
            Self::StaleTarget => "stale_target",
            Self::EntryEvidenceRequired => "entry_evidence_required",
            Self::ProtectedEntry => "protected_entry",
            Self::PreflightUnavailable => "preflight_unavailable",
            Self::InputUnavailable => "input_unavailable",
            Self::AdapterUnavailable => "adapter_unavailable",
            Self::ObservationExpired => "observation_expired",
            Self::StreamStalled => "stream_stalled",
            Self::SurfaceRevoked => "surface_revoked",
            _ => "stale_context",
        }
    }
}

pub(super) fn window_geometry(
    desktop: &dyn DesktopBackend,
    frame: &Observation,
) -> Option<WindowGeometry> {
    let outer_bounds = frame.active_window.as_ref()?.bounds?;
    Some(WindowGeometry {
        outer_bounds,
        visible_frame_bounds: desktop
            .window_geometry(frame.observation_id)
            .filter(|geometry| geometry.outer_bounds == outer_bounds)
            .and_then(|geometry| geometry.visible_frame_bounds),
    })
}

impl Work {
    pub(super) async fn hit_window(
        &self,
        point: (i32, i32),
        window: &WindowIdentity,
    ) -> Result<Option<WindowIdentity>, RefusalCode> {
        let desktop = self.desktop.clone();
        let window = window.clone();
        let task = tokio::task::spawn_blocking(move || desktop.hit_window(point, &window));
        tokio::select! { biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(RefusalCode::StaleContext),
            result = tokio::time::timeout_at(self.ctx.deadline.min(Instant::now()+crate::subprocess::STATELESS_TIMEOUT),task)
                => result.ok().and_then(Result::ok).ok_or(RefusalCode::PreflightUnavailable),
        }
    }

    pub async fn target(
        &self,
        frame: &Observation,
        anchor: Option<(i32, i32)>,
    ) -> Result<TargetBinding, ControlError> {
        let foreground = self.desktop.window_identity(frame);
        let geometry = window_geometry(self.desktop.as_ref(), frame);
        let hit = if let (Some(point), Some(window)) = (anchor, foreground.as_ref()) {
            self.hit_window(point, window)
                .await
                .map_err(|code| self.attempt.as_ref().unwrap().refuse(code))?
        } else {
            None
        };
        let binding = self.binding.reference;
        Ok(TargetBinding {
            observation: ObservationRef {
                surface_id: binding.surface_id,
                observation_id: frame
                    .observation_id
                    .try_into()
                    .map_err(|_| DesktopError::StaleObservation(0))?,
            },
            evidence: SurfaceEvidence {
                binding,
                topology_revision: self.topology,
                layout_revision: self
                    .desktop
                    .layout_revision(frame.observation_id)
                    .unwrap_or(self.topology),
                source_revision: self.desktop.source_revision(frame.observation_id),
                foreground,
                geometry,
                hit,
            },
            anchor,
        })
    }

    pub async fn evaluate(
        &self,
        frame: &Observation,
        pin: &ResolvedAction,
    ) -> Result<PolicyDecision, ControlError> {
        let a = self.attempt.as_ref().expect("admitted step");
        if let Some(bound) = a.bound.get() {
            return Ok(bound.decision());
        }
        let anchor = match pin.step {
            ResolvedStep::Move(t)
            | ResolvedStep::Click { target: t, .. }
            | ResolvedStep::Scroll { target: t, .. }
            | ResolvedStep::Drag { from: t, .. } => Some(t.point),
            _ => None,
        };
        let target = self.target(frame, anchor).await?;
        let action = if a.effect == Effect::ExternalInput {
            PolicyAction::External(
                pin.gesture(a.hold.as_ref())
                    .ok_or_else(|| a.refuse(RefusalCode::InputUnavailable))?,
            )
        } else if let Some(hold) = &a.hold {
            PolicyAction::Hold(hold.clone())
        } else {
            PolicyAction::Native(pin.step.clone())
        };
        let entry = self
            .entry
            .as_ref()
            .map(|v| self.policy.entry(v, target.evidence.foreground.clone()));
        if let Some(TextEntryEvidence::UnknownFocus {
            application,
            window_id,
        }) = &self.entry
            && !target
                .evidence
                .foreground
                .as_ref()
                .is_some_and(|w| w.id == *window_id && w.app.as_ref() == Some(application))
        {
            return Err(ControlError::ReviewRejected(ReviewRejection::FocusChanged));
        }
        let destination = if let ResolvedStep::FocusWindow(query) = &pin.step
            && (!self.policy.gate.settings.allowed_apps.is_empty()
                || self.policy.gate.settings.external.is_some())
            && let Some(windows) = self.wait(self.desktop.list_windows()).await?
            && let crate::desktop::FocusMatch::Unique(w) =
                crate::desktop::focus::pick_focus_window(&windows, query)
        {
            Some(WindowIdentity {
                id: w.id.clone(),
                app: w.app.clone(),
                process_id: None,
                lifetime: None,
            })
        } else {
            None
        };
        {
            let mut p = a.progress.lock().unwrap();
            p.evidence.entry = entry.as_ref().map(|v| v.sample);
            p.evidence.proposed_from.get_or_insert(target.observation);
        }
        let request = PolicyRequest {
            step: a.step.clone(),
            action,
            target,
            destination,
            entry,
            expires_at: a.deadline,
        };
        let decision = self.policy.gate.evaluate(
            &mut self.policy.state.lock().unwrap(),
            request,
            Some(Arc::new(crate::subprocess::OsSupervisor)),
            self.ctx.cancellation_token.clone(),
        );
        let bound = decision.await;
        let decision = bound.decision();
        let _ = a.bound.set(bound);
        a.progress.lock().unwrap().decision = Some(decision);
        if let PolicyDecision::Deny(reason) = decision {
            return Err(a.refuse(reason.refusal_code()));
        }
        Ok(decision)
    }

    pub async fn recheck_policy_target(&self, frame: &Observation) -> Result<(), ControlError> {
        let Some(a) = &self.attempt else {
            return Ok(());
        };
        let bound = a.bound.get().ok_or(ControlError::ReviewRejected(
            ReviewRejection::EvidenceUnavailable,
        ))?;
        let mut live = bound.request().clone();
        live.target.evidence = self.target(frame, live.target.anchor).await?.evidence;
        self.policy
            .gate
            .recheck(&mut self.policy.state.lock().unwrap(), bound, &live)
            .map_err(|code| {
                a.refuse(code);
                ControlError::ReviewRejected(match code {
                    RefusalCode::EntryEvidenceRequired | RefusalCode::ProtectedEntry => {
                        ReviewRejection::EntryBlocked
                    }
                    RefusalCode::StaleTarget => ReviewRejection::TargetChanged,
                    _ => ReviewRejection::AuthorityLost,
                })
            })?;
        Ok(())
    }

    pub async fn preflight(
        &self,
        frame: &Observation,
        anchor: Option<(i32, i32)>,
    ) -> Result<TargetBinding, ControlError> {
        let a = self.attempt.as_ref().expect("admitted step");
        let bound = a
            .bound
            .get()
            .ok_or_else(|| a.refuse(RefusalCode::StaleContext))?;
        let mut live = bound.request().clone();
        let target = self.target(frame, anchor).await?;
        if self.desktop.binding() != self.binding {
            return Err(a.refuse(RefusalCode::SurfaceRevoked));
        }
        // Captures used to recheck a pin are not new proposals.
        live.target.evidence.clone_from(&target.evidence);
        if self.binding.kind != SurfaceKind::Native
            && frame.captured_at.elapsed() > EXTERNAL_EVIDENCE_MAX_AGE
        {
            return Err(a.refuse(RefusalCode::ObservationExpired));
        }
        if a.effect.requires_target_preflight() && self.binding.kind == SurfaceKind::Native {
            match self
                .wait(async { Ok::<_, DesktopError>(self.desktop.preflight(&target).await) })
                .await?
            {
                CheckResult::Changed => return Err(a.refuse(RefusalCode::StaleTarget)),
                CheckResult::Unavailable => return Err(a.refuse(RefusalCode::PreflightUnavailable)),
                CheckResult::Matched => {}
            }
        }
        if live.action.requires_entry_check() {
            live.entry = Some(
                TextEntryEvidence::with_probe(async {
                    let current = self.wait(self.desktop.text_entry_evidence()).await?;
                    Ok::<_, ControlError>(
                        self.policy
                            .entry(&current, target.evidence.foreground.clone()),
                    )
                })
                .await?,
            );
        }
        if anchor != live.target.anchor && !self.continuous {
            return Err(a.refuse(RefusalCode::StaleTarget));
        }
        self.policy
            .gate
            .recheck(&mut self.policy.state.lock().unwrap(), bound, &live)
            .map_err(|code| a.refuse(code))?;
        Ok(target)
    }
}

impl ResolvedAction {
    pub(super) fn gesture(&self, hold: Option<&HoldSpec>) -> Option<SurfaceGesture> {
        if let Some(spec) = hold {
            return Some(SurfaceGesture::Hold(spec.clone()));
        }
        let norm =
            |t: ResolvedTarget| NormPoint::from_pixel(self.bounds, t.point.0, t.point.1).ok();
        Some(match &self.step {
            ResolvedStep::Move(t) => SurfaceGesture::Move { point: norm(*t)? },
            ResolvedStep::Click {
                target,
                button,
                count,
            } => SurfaceGesture::Click {
                point: norm(*target)?,
                button: *button,
                count: *count,
            },
            ResolvedStep::Scroll { target, delta } => SurfaceGesture::Scroll {
                target: norm(*target)?,
                delta: *delta,
            },
            ResolvedStep::Drag { from, to } => SurfaceGesture::Drag {
                from: norm(*from)?,
                to: norm(*to)?,
                button: MouseButton::Left,
            },
            ResolvedStep::Key { chord } => SurfaceGesture::Key {
                chord: chord.clone(),
            },
            ResolvedStep::Text(t) => SurfaceGesture::Text(t.clone()),
            _ => return None,
        })
    }
}
