//! Capture and actuation are independently negotiated on the bound adapter.
use std::fs::File;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};

use super::{
    ApplicationDisposition, GestureSet, SceneInvalidated, StepRef, SurfaceBindingRef,
    SurfaceGesture, SurfaceKind,
    frame::{FrameAck, FrameFormat, LocalFrame},
};
use crate::{
    config::{ExternalSurfaceSettings, HARD_MAX_HOLD_MS},
    control::{HeldInputs, InterventionKind, InterventionOrigin, RefusalCode, SupersessionReason},
    desktop::ObservationRef,
    host::SurfaceCapabilities,
};

mod feedback;
mod process;
pub use process::AdapterDesktop;
mod gesture;
mod watchdog;

pub use feedback::validate_summary;
pub(crate) use gesture::{normalize_key, valid_hold};
pub use watchdog::*;

pub trait ObservationSource: Send + Sync {
    fn describe(&self) -> BoxFuture<'_, Result<SurfaceCapabilities, RefusalCode>>;
    fn capture(&self, binding: SurfaceBindingRef)
    -> BoxFuture<'_, Result<LocalFrame, RefusalCode>>;
    fn cancel(&self, binding: SurfaceBindingRef);
}

pub trait ExternalActuator: Send + Sync {
    /// Unscaled source raster before client delivery sizing.
    fn source_raster(&self, _id: u64) -> Option<(u32, u32)> {
        None
    }
    fn dispatch(&self, request: Dispatch) -> BoxFuture<'_, Result<AdapterSettlement, RefusalCode>>;
    /// Queued actuators must check eligibility just before writing the request.
    fn dispatch_if(
        &self,
        request: Dispatch,
        eligible: Box<dyn FnOnce() -> bool + Send>,
    ) -> BoxFuture<'_, Result<AdapterSettlement, RefusalCode>> {
        if eligible() {
            self.dispatch(request)
        } else {
            Box::pin(async { Err(RefusalCode::StaleContext) })
        }
    }
    fn cancel(&self, step: &StepRef);
    fn release_all(
        &self,
        binding: SurfaceBindingRef,
    ) -> BoxFuture<'_, Result<HeldInputs, RefusalCode>>;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dispatch {
    pub binding: SurfaceBindingRef,
    pub step: StepRef,
    pub observation: ObservationRef,
    pub gesture: SurfaceGesture,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterSettlement {
    pub step: StepRef,
    pub application: ApplicationDisposition,
    #[serde(with = "crate::decimal")]
    pub state_revision: u64,
    pub held_inputs: HeldInputs,
    #[serde(default, with = "feedback")]
    pub feedback: Option<StateSummary>,
}

pub const MAX_FEEDBACK_BYTES: usize = 4096;
pub const MAX_FEEDBACK_FIELDS: usize = 32;

/// Untrusted, read-only feedback. No nested objects or executable operations.
pub type StateSummary = std::collections::BTreeMap<String, Scalar>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Scalar {
    Bool(bool),
    Number(serde_json::Number),
    Text(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RuntimeMessage {
    Describe(SurfaceBindingRef),
    Capture(SurfaceBindingRef),
    Dispatch(Dispatch),
    Cancel {
        binding: SurfaceBindingRef,
        /// None cancels capture. A step targets an admitted gesture.
        step: Option<StepRef>,
    },
    ReleaseAll(SurfaceBindingRef),
    Revoke(SurfaceBindingRef),
    HealthChallenge(Health),
    FrameAck(FrameAck),
    Close,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AdapterMessage {
    Description(SurfaceCapabilities),
    /// Followed by one binary LocalFrame record, never inline pixel data.
    Frame,
    Received(StepRef),
    Settled(AdapterSettlement),
    Invalidated {
        binding: SurfaceBindingRef,
        scene: SceneInvalidated,
    },
    ExternalOperator {
        binding: SurfaceBindingRef,
        #[serde(with = "crate::decimal")]
        report_id: u64,
    },
    HealthResponse(Health),
    FrameAck(FrameAck),
    Close,
}

/// The adapter supplies an independently opened lock file for its target.
/// Keep the lock through cancellation and input reconciliation.
pub struct ExternalSurface {
    _target: File,
    revoked: tokio_util::sync::CancellationToken,
    binding: SurfaceBindingRef,
    capabilities: SurfaceCapabilities,
}

impl ExternalSurface {
    pub fn attach(
        target: File,
        binding: SurfaceBindingRef,
        mut description: SurfaceCapabilities,
        settings: &ExternalSurfaceSettings,
        max_hold_ms: u16,
    ) -> Result<Self, RefusalCode> {
        if description.binding_generation != binding.binding_generation
            || description.kind == SurfaceKind::Native
            || !description
                .frame_formats
                .iter()
                .any(|f| *f != FrameFormat::Rept)
        {
            return Err(RefusalCode::AdapterUnavailable);
        }
        if settings.allow_control && description.kind == SurfaceKind::ExternalControl {
            description.gestures.text &= settings.allow_text;
            description.max_hold_ms = if description.gestures.hold {
                description
                    .max_hold_ms
                    .min(max_hold_ms)
                    .min(HARD_MAX_HOLD_MS)
            } else {
                0
            };
            description.gestures.hold = description.max_hold_ms != 0;
        } else {
            description.kind = SurfaceKind::ExternalCapture;
            description.gestures = GestureSet::default();
            description.max_hold_ms = 0;
        }
        target
            .try_lock()
            .map_err(|_| RefusalCode::AdapterUnavailable)?;
        Ok(Self {
            _target: target,
            revoked: Default::default(),
            binding,
            capabilities: description,
        })
    }

    pub(crate) fn revoke(&self) {
        self.revoked.cancel();
    }

    pub(crate) fn revoked(&self) -> bool {
        self.revoked.is_cancelled()
    }

    pub fn binding(&self) -> SurfaceBindingRef {
        self.binding
    }

    pub fn capabilities(&self) -> &SurfaceCapabilities {
        &self.capabilities
    }

    /// Cancellation and release check the binding alone, independently of
    /// gesture availability, observation freshness and admission queues.
    pub fn validate_request(&self, message: &RuntimeMessage) -> Result<(), RefusalCode> {
        use RuntimeMessage::*;
        let binding = match message {
            Dispatch(request) => return self.validate_dispatch(request),
            Describe(binding)
            | Capture(binding)
            | Cancel { binding, .. }
            | ReleaseAll(binding)
            | Revoke(binding)
            | HealthChallenge(Health { binding, .. }) => binding,
            FrameAck(_) | Close => return Ok(()),
        };
        if self.revoked() || *binding != self.binding {
            return Err(RefusalCode::SurfaceRevoked);
        }
        Ok(())
    }

    pub fn validate_dispatch(&self, request: &Dispatch) -> Result<(), RefusalCode> {
        if self.revoked()
            || request.binding != self.binding
            || request.observation.surface_id != self.binding.surface_id
        {
            return Err(RefusalCode::SurfaceRevoked);
        }
        if self.capabilities.kind != SurfaceKind::ExternalControl
            || !gesture::permitted(&request.gesture, &self.capabilities)
        {
            return Err(RefusalCode::InputUnavailable);
        }
        Ok(())
    }

    /// Both messages correlate by StepRef. Only Settled reports application.
    pub fn validate_step_reply(
        &self,
        active: &Dispatch,
        message: &AdapterMessage,
    ) -> Result<(), RefusalCode> {
        if self.revoked() || active.binding != self.binding {
            return Err(RefusalCode::SurfaceRevoked);
        }
        match message {
            AdapterMessage::Received(step) if step == &active.step => Ok(()),
            AdapterMessage::Settled(reply) if reply.step == active.step => {
                if let Some(summary) = &reply.feedback {
                    validate_summary(summary).map_err(|_| RefusalCode::AdapterUnavailable)?;
                }
                Ok(())
            }
            _ => Err(RefusalCode::StaleContext),
        }
    }

    /// Identify exactly the work to fence and release. The revision names the
    /// invalidated observation. A newer sample needs its own admission.
    pub fn invalidation(
        &self,
        binding: SurfaceBindingRef,
        scene: &SceneInvalidated,
        active: &Dispatch,
        source_revision: u64,
    ) -> Result<InterventionKind, RefusalCode> {
        if self.revoked() || self.binding != binding || active.binding != binding {
            return Err(RefusalCode::SurfaceRevoked);
        }
        if scene.step != active.step
            || scene.observation != active.observation
            || scene.observation.surface_id != binding.surface_id
            || scene.source_revision != source_revision
        {
            return Err(RefusalCode::StaleContext);
        }
        Ok(InterventionKind::Superseded {
            reason: SupersessionReason::SceneInvalidated,
            retired_origin: scene.step.origin.clone(),
        })
    }

    pub fn operator(
        &self,
        binding: SurfaceBindingRef,
        report_id: u64,
    ) -> Result<InterventionOrigin, RefusalCode> {
        if self.revoked() || binding != self.binding {
            return Err(RefusalCode::SurfaceRevoked);
        }
        Ok(InterventionOrigin::ExternalOperator { binding, report_id })
    }
}

#[cfg(test)]
mod tests;
