//! The Session's exclusive binding and the fixed external gesture vocabulary.
use serde::{Deserialize, Serialize};

use crate::{
    control::{HoldSpec, StepRef},
    decimal,
    desktop::{MouseButton, NormPoint, ObservationRef},
};

pub mod external;
pub mod frame;
pub mod local;
pub mod pacing;
pub mod tap;

pub use external::{
    AdapterMessage, AdapterSettlement, Dispatch, ExternalActuator, ObservationSource,
    RuntimeMessage,
};
pub use local::{
    ConnectionBinding, ConnectionScope, LocalConnection, OwnerRestrictedListener, TapTransport,
};
pub use pacing::{CapturePriority, FramePacer};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SurfaceBindingRef {
    #[serde(with = "decimal")]
    pub surface_id: u64,
    #[serde(with = "decimal")]
    pub binding_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceBinding {
    pub reference: SurfaceBindingRef,
    pub kind: SurfaceKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceKind {
    Native,
    ExternalCapture,
    ExternalControl,
}

/// Only resolved gestures cross the actuator boundary. Text is literal and opt-in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SurfaceGesture {
    Move {
        point: NormPoint,
    },
    Click {
        point: NormPoint,
        button: MouseButton,
        count: u8,
    },
    Drag {
        from: NormPoint,
        to: NormPoint,
        button: MouseButton,
    },
    Scroll {
        target: NormPoint,
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Hold(HoldSpec),
    Text(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GestureSet {
    pub r#move: bool,
    pub click: bool,
    pub drag: bool,
    pub scroll: bool,
    pub key: bool,
    pub hold: bool,
    pub text: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationDisposition {
    Rejected,
    Applied,
    Partial,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneInvalidated {
    pub observation: ObservationRef,
    pub step: StepRef,
    #[serde(with = "decimal")]
    pub source_revision: u64,
}
