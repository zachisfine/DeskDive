use super::{Effect, ResolvedStep};
use crate::control::{
    Action, HeldGroup, HeldKeys, HoldSpec, Modifier, SurfaceGesture, Update, gate,
};
use serde::Serialize;

/// The only action information disclosed to an evaluator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionClass {
    ReadOnly,
    Move,
    Click,
    Drag,
    Scroll,
    Key,
    Text,
    Hold,
    FocusWindow,
    LaunchApp,
    OpenUrl,
    StillExport,
}

/// Chosen by Owner after resolution and capability checks. External gestures
/// have already been admitted for the bound surface.
#[derive(Clone, PartialEq)]
pub enum PolicyAction {
    ReadOnly,
    Native(ResolvedStep),
    Hold(HoldSpec),
    External(SurfaceGesture),
    Stop,
    Pause,
    Revoke,
    Release,
    ReleaseAll,
    HeldInputCleanup,
}

impl PolicyAction {
    pub(super) fn targets_point(&self) -> bool {
        match self {
            Self::Hold(hold) | Self::External(SurfaceGesture::Hold(hold)) => {
                matches!(hold.inputs, HeldGroup::Button { .. })
            }
            _ => matches!(
                self.classification(),
                Some((
                    _,
                    ActionClass::Move
                        | ActionClass::Click
                        | ActionClass::Drag
                        | ActionClass::Scroll
                ))
            ),
        }
    }

    /// Use the same entry classifier for direct steps and resolved paste chords.
    pub fn requires_entry_check(&self) -> bool {
        match self {
            Self::Native(ResolvedStep::Text(_)) | Self::External(SurfaceGesture::Text(_)) => true,
            Self::Native(ResolvedStep::Key { chord })
            | Self::External(SurfaceGesture::Key { chord }) => entry_chord(chord.clone()),
            Self::Hold(hold) | Self::External(SurfaceGesture::Hold(hold)) => {
                let HeldGroup::Keys { keys, modifier } = &hold.inputs else {
                    return false;
                };
                let mut chord = match keys {
                    HeldKeys::One(keys) => keys.to_vec(),
                    HeldKeys::Two(keys) => keys.to_vec(),
                };
                match modifier {
                    Some(Modifier::Shift) => chord.insert(0, "Shift".into()),
                    Some(Modifier::Meta) => chord.insert(0, "Meta".into()),
                    _ => {}
                }
                entry_chord(chord)
            }
            _ => false,
        }
    }

    /// Route these directly, before acquiring evidence or queuing work.
    pub fn bypasses_policy(&self) -> bool {
        self.classification().is_none()
    }

    pub fn classification(&self) -> Option<(Effect, ActionClass)> {
        use ActionClass as Class;
        use ResolvedStep as Step;
        use SurfaceGesture as Gesture;
        Some(match self {
            Self::Stop
            | Self::Pause
            | Self::Revoke
            | Self::Release
            | Self::ReleaseAll
            | Self::HeldInputCleanup => return None,
            Self::ReadOnly | Self::Native(Step::Wait(_)) => (Effect::ReadOnly, Class::ReadOnly),
            Self::Native(Step::StillExport) => (Effect::StillExport, Class::StillExport),
            Self::Native(Step::Move(_)) => (Effect::DesktopInput, Class::Move),
            Self::Native(Step::Click { .. }) => (Effect::DesktopInput, Class::Click),
            Self::Native(Step::Drag { .. }) => (Effect::DesktopInput, Class::Drag),
            Self::Native(Step::Scroll { .. }) => (Effect::DesktopInput, Class::Scroll),
            Self::Native(Step::Key { .. }) => (Effect::DesktopInput, Class::Key),
            Self::Native(Step::Text(_)) => (Effect::DesktopInput, Class::Text),
            Self::Native(Step::FocusWindow(_)) => (Effect::DesktopInput, Class::FocusWindow),
            Self::Native(Step::LaunchApp(_)) => (Effect::DesktopInput, Class::LaunchApp),
            Self::Native(Step::OpenUrl(_)) => (Effect::DesktopInput, Class::OpenUrl),
            Self::Hold(_) => (Effect::DesktopInput, Class::Hold),
            Self::External(gesture) => (
                Effect::ExternalInput,
                match gesture {
                    Gesture::Move { .. } => Class::Move,
                    Gesture::Click { .. } => Class::Click,
                    Gesture::Drag { .. } => Class::Drag,
                    Gesture::Scroll { .. } => Class::Scroll,
                    Gesture::Key { .. } => Class::Key,
                    Gesture::Text(_) => Class::Text,
                    Gesture::Hold(_) => Class::Hold,
                },
            ),
        })
    }
}

fn entry_chord(chord: Vec<String>) -> bool {
    gate::protected_entry(&Update::Ready(Action::Key { chord }))
}
