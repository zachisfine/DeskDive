use crate::desktop::{MouseButton, NormPoint, ObservationRef};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldSpec {
    pub inputs: HeldGroup,
    pub duration_ms: NonZeroU16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HeldGroup {
    Keys {
        keys: HeldKeys,
        modifier: Option<Modifier>,
    },
    Button {
        button: MouseButton,
        anchor: NormPoint,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HeldKeys {
    One([String; 1]),
    Two([String; 2]),
}

impl std::fmt::Debug for HeldKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldKeys")
            .field(
                "count",
                &match self {
                    Self::One(_) => 1,
                    Self::Two(_) => 2,
                },
            )
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modifier {
    Shift,
    Control,
    Alt,
    Meta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldState {
    Free,
    Reserved,
    Pressing,
    Held,
    Releasing,
    Released,
    ReleasePending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldInputState {
    Known,
    ReleasePending,
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldInput {
    Key(String),
    Button(MouseButton),
    Modifier(Modifier),
}

impl std::fmt::Debug for HeldInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Key { .. } => "HeldInput::Key",
            Self::Button { .. } => "HeldInput::Button",
            Self::Modifier { .. } => "HeldInput::Modifier",
        })
    }
}

impl Default for HeldInputs {
    fn default() -> Self {
        Self {
            state: HeldInputState::Known,
            keys: Vec::new(),
            buttons: Vec::new(),
            modifiers: Vec::new(),
            unresolved: Vec::new(),
        }
    }
}

impl HeldInputs {
    /// Unknown edges must not become a report of zero held inputs.
    pub(super) fn known_count(&self) -> Option<usize> {
        (self.state == HeldInputState::Known && self.unresolved.is_empty())
            .then_some(self.keys.len() + self.buttons.len() + self.modifiers.len())
    }

    pub fn clear(&self) -> bool {
        self.state == HeldInputState::Known
            && self.keys.is_empty()
            && self.buttons.is_empty()
            && self.modifiers.is_empty()
            && self.unresolved.is_empty()
    }
}

/// Owner and actuator receipt. Only counts and uncertainty may reach the event stream.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeldInputs {
    pub state: HeldInputState,
    pub keys: Vec<String>,
    pub buttons: Vec<MouseButton>,
    pub modifiers: Vec<Modifier>,
    pub unresolved: Vec<HeldInput>,
}

impl std::fmt::Debug for HeldInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldInputs")
            .field("state", &self.state)
            .field("keys", &self.keys.len())
            .field("buttons", &self.buttons.len())
            .field("modifiers", &self.modifiers.len())
            .field("unresolved", &self.unresolved.len())
            .finish_non_exhaustive()
    }
}

use super::{
    Action, ControlError, DesktopBackend, DesktopError, DispatchDisposition, Instant, Observation,
    Receipt, RefusalCode, ResultMsg, SurfaceKind, Target, Update,
    execution::{Attempt, EXTERNAL_EVIDENCE_MAX_AGE},
    work::{self, Work},
};
use crate::surface::{
    ApplicationDisposition,
    external::{AdapterMessage, Dispatch},
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

impl Modifier {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Shift => "shift",
            Self::Control => "ctrl",
            Self::Alt => "alt",
            Self::Meta => "meta",
        }
    }
}

impl HeldGroup {
    pub(super) fn edge_count(&self) -> usize {
        match self {
            Self::Button { .. } => 1,
            Self::Keys { keys, modifier } => {
                let n = match keys {
                    HeldKeys::One(_) => 1,
                    HeldKeys::Two(_) => 2,
                };
                n + usize::from(modifier.is_some())
            }
        }
    }

    pub(crate) fn edges(&self) -> Vec<HeldInput> {
        match self {
            Self::Button { button, .. } => vec![HeldInput::Button(*button)],
            Self::Keys { keys, modifier } => {
                let names: &[String] = match keys {
                    HeldKeys::One(names) => names,
                    HeldKeys::Two(names) => names,
                };
                modifier
                    .iter()
                    .copied()
                    .map(HeldInput::Modifier)
                    .chain(names.iter().cloned().map(HeldInput::Key))
                    .collect()
            }
        }
    }
}

impl HoldSpec {
    // Reuse the ordinary protected-entry and mandatory review floors. Only
    // the original bounded Hold ever reaches the actuator.
    pub(super) fn safety_update(&self) -> Update {
        Update::Ready(match &self.inputs {
            HeldGroup::Button { button, anchor } => Action::Click {
                target: Target::Point(*anchor),
                button: *button,
                count: 1,
            },
            HeldGroup::Keys { .. } => Action::Key {
                chord: self
                    .inputs
                    .edges()
                    .into_iter()
                    .map(|e| match e {
                        HeldInput::Key(k) => k,
                        HeldInput::Modifier(m) => m.name().into(),
                        _ => unreachable!(),
                    })
                    .collect(),
            },
        })
    }
}

pub(super) async fn release(desktop: &Arc<dyn DesktopBackend>) -> Result<(), DesktopError> {
    if let Some((surface, actuator)) = desktop.external() {
        if desktop.binding().kind == SurfaceKind::ExternalCapture {
            return Ok(());
        }
        match actuator.release_all(surface.binding()).await {
            Ok(held) if held.clear() => Ok(()),
            Err(RefusalCode::SurfaceRevoked) => {
                Err(DesktopError::Preflight(RefusalCode::SurfaceRevoked))
            }
            _ => Err(DesktopError::Unavailable("release_pending".into())),
        }
    } else {
        desktop.release_all_inputs().await
    }
}

fn transport_lost(error: &DesktopError) -> bool {
    matches!(error, DesktopError::Preflight(RefusalCode::SurfaceRevoked))
}

async fn retry_release(desktop: &Arc<dyn DesktopBackend>) -> Result<(), DesktopError> {
    if desktop.external().is_some() {
        return release(desktop).await;
    }
    // Native drivers can block synchronously. If the retry task is dropped,
    // also wake a worker waiting on an asynchronous backend during teardown.
    let desktop = desktop.clone();
    let runtime = tokio::runtime::Handle::current();
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(cancel.run_until_cancelled(release(&desktop)))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(Err(DesktopError::Cancelled))
}

// An independent live check while down is pending or held. Release and the
// hard deadline never wait for the check to finish.
async fn target_lost(
    desktop: &dyn DesktopBackend,
    binding: super::SurfaceBinding,
    pin: &crate::desktop::TargetBinding,
) {
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if desktop.binding() != binding
            || desktop.external().is_some_and(|(s, _)| s.revoked())
            || desktop
                .layout_revision(pin.observation.observation_id.get())
                .is_some_and(|r| r != pin.evidence.layout_revision)
            || (binding.kind == SurfaceKind::Native
                && desktop.preflight(pin).await != crate::desktop::CheckResult::Matched)
        {
            return;
        }
    }
}

impl Attempt {
    // The writer and interruption path decide under one lock. The helper
    // starts I/O only after this callback has returned.
    fn begin_external_write(
        &self,
        observation: ObservationRef,
        captured_at: Instant,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> bool {
        let mut p = self.progress.lock().unwrap();
        let now = Instant::now();
        if p.refusal.is_some()
            || self.release.is_cancelled()
            || cancel.is_cancelled()
            || now >= deadline
        {
            return false;
        }
        if now.duration_since(captured_at) > EXTERNAL_EVIDENCE_MAX_AGE {
            p.refusal = Some(RefusalCode::ObservationExpired);
            return false;
        }
        p.dispatch = DispatchDisposition::Uncertain;
        p.evidence.dispatched_against = Some(observation);
        true
    }

    fn interrupt_external_write(&self, code: RefusalCode) -> DispatchDisposition {
        let mut p = self.progress.lock().unwrap();
        if p.dispatch == DispatchDisposition::NotDispatched {
            // A queued callback can still run after the receiver is gone.
            p.refusal.get_or_insert(code);
        } else {
            p.application = Some(ApplicationDisposition::Unknown);
            p.held = Some(HeldInputs {
                state: HeldInputState::Unknown,
                ..Default::default()
            });
        }
        p.dispatch
    }
}

impl Work {
    pub(super) async fn fixed_gesture(
        &self,
        frame: &Observation,
        a: &Arc<Attempt>,
    ) -> Result<ResultMsg, ControlError> {
        use DispatchDisposition::*;
        let bound = a
            .bound
            .get()
            .ok_or_else(|| a.refuse(RefusalCode::StaleContext))?;
        if a.release.is_cancelled() {
            return Err(DesktopError::Cancelled.into());
        }
        let pin = self.preflight(frame, bound.request().target.anchor).await?;
        let id = frame.observation_id;
        let captured_at = frame.captured_at;
        let started_at = Instant::now();
        let mut deadline = a.deadline.min(self.ctx.deadline);
        if let Some(spec) = &a.hold {
            deadline =
                deadline.min(started_at + Duration::from_millis(spec.duration_ms.get().into()));
        }
        if deadline <= started_at
            || a.release.is_cancelled()
            || self.ctx.cancellation_token.is_cancelled()
        {
            return Err(DesktopError::Cancelled.into());
        }
        // The timer and compensating up must keep running even when Owner
        // is servicing a backlog of status, Stop or Release requests.
        let desktop = self.desktop.clone();
        let binding = self.binding;
        let cancel = self.ctx.cancellation_token.clone();
        let attempt = a.clone();
        tokio::spawn(async move {
            let a = &attempt;
            let bound = a.bound.get().unwrap();
            if cancel.is_cancelled() || a.release.is_cancelled() || Instant::now() >= deadline {
                return Err(DesktopError::Cancelled.into());
            }
            let mut late: Option<futures::future::BoxFuture<'static, ()>> = None;
            let mut failed = false;
            let mut cleanup = a.hold.is_some();
            let mut loss = std::pin::pin!(target_lost(desktop.as_ref(), binding, &pin));
            if let Some((surface, actuator)) = desktop.external() {
                let super::policy::PolicyAction::External(gesture) = &bound.request().action else {
                    return Err(a.refuse(RefusalCode::InputUnavailable));
                };
                let dispatch = Dispatch {
                    binding: binding.reference,
                    step: a.step.clone(),
                    observation: pin.observation,
                    gesture: gesture.clone(),
                };
                surface
                    .validate_dispatch(&dispatch)
                    .map_err(|code| a.refuse(code))?;
                let _ = a.dispatch.set(dispatch.clone());
                if cleanup {
                    *a.phase.lock().unwrap() = HoldState::Pressing;
                }
                let adapter = desktop.clone();
                let request = dispatch.clone();
                let writer = a.clone();
                let cancelled = cancel.clone();
                let mut delivery = Box::pin(async move {
                    let (_, actuator) = adapter.external().ok_or(RefusalCode::SurfaceRevoked)?;
                    let eligible = move || {
                        writer.begin_external_write(
                            request.observation,
                            captured_at,
                            deadline,
                            &cancelled,
                        )
                    };
                    actuator.dispatch_if(request, Box::new(eligible)).await
                });
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    _ = a.release.cancelled() => None,
                    _ = tokio::time::sleep_until(deadline) => None,
                    _ = &mut loss, if a.hold.is_some() => None,
                    reply = &mut delivery => Some(reply),
                };
                if let Some(Ok(reply)) = &result
                    && surface
                        .validate_step_reply(&dispatch, &AdapterMessage::Settled(reply.clone()))
                        .is_ok()
                {
                    let disposition = match reply.application {
                        ApplicationDisposition::Applied => Dispatched,
                        ApplicationDisposition::Partial => Partial,
                        ApplicationDisposition::Rejected => NotDispatched,
                        ApplicationDisposition::Unknown => Uncertain,
                    };
                    {
                        let mut p = a.progress.lock().unwrap();
                        p.dispatch = disposition;
                        p.application = Some(reply.application);
                        p.held = Some(reply.held_inputs.clone());
                    }
                    failed = disposition != Dispatched;
                    cleanup |= failed || !reply.held_inputs.clear();
                    if !failed && a.hold.is_some() && !reply.held_inputs.clear() {
                        *a.phase.lock().unwrap() = HoldState::Held;
                        tokio::select! {
                            _=cancel.cancelled()=>{},
                            _=a.release.cancelled()=>{},
                            _=tokio::time::sleep_until(deadline)=>{},
                            _=&mut loss=>{},
                        }
                    }
                } else {
                    failed = true;
                    cleanup = true;
                    let interrupted = result.is_none();
                    let code = result
                        .and_then(Result::err)
                        .unwrap_or(RefusalCode::StaleContext);
                    if a.interrupt_external_write(code) == Uncertain {
                        actuator.cancel(&a.step);
                        if interrupted && a.hold.is_some() {
                            // An early up cannot settle a down already being written.
                            late = Some(Box::pin(async move {
                                let _ = delivery.await;
                            }));
                        }
                    }
                }
            } else {
                let spec = a
                    .hold
                    .as_ref()
                    .ok_or_else(|| a.refuse(RefusalCode::InputUnavailable))?;
                if binding.kind != SurfaceKind::Native || !desktop.supports_hold() {
                    return Err(a.refuse(RefusalCode::InputUnavailable));
                }
                let driver = desktop.clone();
                let group = spec.inputs.clone();
                let token = a.release.clone();
                *a.phase.lock().unwrap() = HoldState::Pressing;
                let pin = pin.clone();
                let mut down =
                    tokio::spawn(async move { driver.press_group(group, pin, token).await });
                let result = tokio::select! {
                    biased;
                    reply=&mut down=>Some(reply),
                    _=a.release.cancelled()=>None,
                    _=cancel.cancelled()=>None,
                    _=tokio::time::sleep_until(deadline)=>None,
                    _=&mut loss=>None,
                };
                match result {
                    Some(Ok(Ok(()))) => {
                        *a.phase.lock().unwrap() = HoldState::Held;
                        a.mark(id, Dispatched);
                        tokio::select! {
                            _=a.release.cancelled()=>{},
                            _=cancel.cancelled()=>{},
                            _=tokio::time::sleep_until(deadline)=>{},
                            _=&mut loss=>{},
                        }
                    }
                    Some(Ok(Err(DesktopError::Preflight(code)))) => {
                        failed = true;
                        a.refuse(code);
                        if desktop.held_inputs().is_some_and(|h| !h.clear()) {
                            a.mark(id, Partial);
                        }
                    }
                    other => {
                        failed = true;
                        if other.is_none() {
                            late = Some(Box::pin(async move {
                                let _ = down.await;
                            }));
                        }
                        a.mark(id, Uncertain);
                    }
                }
            }
            if cleanup {
                *a.phase.lock().unwrap() = HoldState::Releasing;
                a.release.cancel();
                let released = release(&desktop).await;
                if released.is_err() || late.is_some() {
                    failed = true;
                    *a.phase.lock().unwrap() = HoldState::ReleasePending;
                    let mut pending = desktop
                        .held_inputs()
                        .or_else(|| a.progress.lock().unwrap().held.clone())
                        .unwrap_or_default();
                    pending.state = HeldInputState::ReleasePending;
                    if let Some(spec) = &a.hold {
                        pending.unresolved = spec.inputs.edges();
                    }
                    a.progress.lock().unwrap().held = Some(pending);
                    if released.as_ref().is_err_and(transport_lost) {
                        a.reconciled.notify_one();
                    } else {
                        let desktop = desktop.clone();
                        let attempt = a.clone();
                        tokio::spawn(async move {
                            if let Some(down) = late {
                                down.await;
                            }
                            loop {
                                match retry_release(&desktop).await {
                                    Ok(()) => {
                                        // Publish both fields in settle_attempt's lock order.
                                        let mut progress = attempt.progress.lock().unwrap();
                                        progress.held = Some(HeldInputs::default());
                                        *attempt.phase.lock().unwrap() = HoldState::Released;
                                        break;
                                    }
                                    Err(error) if transport_lost(&error) => break,
                                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                                }
                            }
                            attempt.reconciled.notify_one();
                        });
                    }
                } else {
                    *a.phase.lock().unwrap() = HoldState::Released;
                    a.progress.lock().unwrap().held = Some(HeldInputs::default());
                }
            }
            let receipt = Receipt {
                observation_id: id,
                started_at,
                completed_at: Instant::now(),
            };
            if failed {
                let (dispatch, code) = {
                    let p = a.progress.lock().unwrap();
                    (p.dispatch, p.refusal)
                };
                if dispatch == NotDispatched {
                    return Err(a.refuse(code.unwrap_or(RefusalCode::InputUnavailable)));
                }
                return Ok(ResultMsg::AppliedUnverified {
                    receipt,
                    reason: "Gesture outcome or input release unverified".into(),
                });
            }
            Ok(work::executed(receipt, None))
        })
        .await
        .map_err(|_| ControlError::Unavailable)?
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn stale_context_and_the_queued_writer_cannot_both_win() {
    use super::{Effect, ProposalOrigin, StepRef};
    use DispatchDisposition::{NotDispatched, Uncertain};

    let observation = ObservationRef {
        surface_id: 1,
        observation_id: 1.try_into().unwrap(),
    };
    let step = StepRef {
        origin: ProposalOrigin {
            session_id: "session".into(),
            epoch: Default::default(),
            turn_id: 1,
            generation_id: 1,
        },
        proposal_id: 1,
        step_index: 0,
    };
    let now = Instant::now();
    let deadline = now + Duration::from_millis(100);
    let attempt = || {
        Attempt::new(
            step.clone(),
            Effect::ExternalInput,
            Default::default(),
            deadline,
        )
    };
    let cancel = CancellationToken::new();
    let write = |a: &Attempt| a.begin_external_write(observation, now, deadline, &cancel);
    // A failed receiver can race the blocking writer without cancelling either token.
    let queued = attempt();
    assert_eq!(
        queued.interrupt_external_write(RefusalCode::StaleContext),
        NotDispatched
    );
    assert!(!write(&queued));
    let started = attempt();
    assert!(write(&started));
    assert_eq!(
        started.interrupt_external_write(RefusalCode::StaleContext),
        Uncertain
    );
    assert_eq!(started.progress.lock().unwrap().refusal, None);
}
