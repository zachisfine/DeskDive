use super::*;
use crate::{
    control::{Action, ActionBlockStep, ControlValidation, HeldGroup, HeldKeys},
    models::Target,
    surface::external::normalize_key,
};

fn point(p: &mut NormPoint) -> Result<(), HostError> {
    if !(0.0..=1.0).contains(&p.x) || !(0.0..=1.0).contains(&p.y) {
        return Err(HostError::Invalid("coordinate outside [0, 1]".into()));
    }
    finite_point(p)
}

fn finite_point(p: &mut NormPoint) -> Result<(), HostError> {
    for axis in [&mut p.x, &mut p.y] {
        if !axis.is_finite() {
            return Err(HostError::Invalid("non-finite coordinate".into()));
        }
        if *axis == 0.0 {
            *axis = 0.0;
        }
    }
    Ok(())
}

fn target(t: &mut Target) -> Result<(), HostError> {
    if let Target::Point(p) = t {
        point(p)?;
    }
    Ok(())
}

fn keys(chord: &mut [String]) {
    for key in chord {
        if let Some(name) = normalize_key(key) {
            *key = name;
        }
    }
}

fn shapes(changes: &mut [OverlayShape]) -> Result<(), HostError> {
    for shape in changes {
        match shape {
            OverlayShape::Circle { center, radius_px } => {
                point(center)?;
                if !radius_px.is_finite() || *radius_px <= 0.0 {
                    return Err(HostError::Invalid("invalid circle radius".into()));
                }
            }
            OverlayShape::Arrow { from, to } => {
                point(from)?;
                point(to)?;
            }
            OverlayShape::Label { at, .. } => point(at)?,
            OverlayShape::Box { .. } => {}
        }
    }
    Ok(())
}

fn action(a: &mut Action) -> Result<(), HostError> {
    match a {
        Action::Move { target: t }
        | Action::Click { target: t, .. }
        | Action::Scroll { target: t, .. }
        | Action::Inspect { target: Some(t) } => target(t)?,
        Action::Drag { from, to } => {
            target(from)?;
            target(to)?;
        }
        Action::Key { chord } => keys(chord),
        Action::Text(text) if text == "\x08" => {
            *a = Action::Key {
                chord: vec!["Backspace".into()],
            };
        }
        Action::Circle { center, .. } => point(center)?,
        Action::Arrow { from, to } => {
            point(from)?;
            point(to)?;
        }
        Action::Label { at, .. } => point(at)?,
        _ => {}
    }
    Ok(())
}

fn update(value: &mut Update) -> Result<(), HostError> {
    match value {
        Update::Ready(a) => action(a)?,
        Update::Block(block) => {
            let mut steps = block.steps().to_vec();
            for step in &mut steps {
                match step {
                    ActionBlockStep::Move { target: t }
                    | ActionBlockStep::Click { target: t, .. }
                    | ActionBlockStep::Scroll { target: t, .. } => target(t)?,
                    ActionBlockStep::PressKey { chord } => keys(chord),
                    ActionBlockStep::TypeText { text } if text == "\x08" => {
                        *step = ActionBlockStep::PressKey {
                            chord: vec!["Backspace".into()],
                        };
                    }
                    _ => {}
                }
            }
            *block = steps.try_into()?;
        }
        Update::SceneDelta { changes, .. } => shapes(changes)?,
        Update::SemanticAction { intent, .. } => {
            intent.make_ascii_lowercase();
            match intent.as_str() {
                "paste" => *intent = "clipboard_paste".into(),
                "launch" => *intent = "launch_app".into(),
                "focus" => *intent = "focus_window".into(),
                _ => {}
            }
        }
        _ => {}
    }
    ControlValidation::update(value)?;
    Ok(())
}

impl CanonicalMutation {
    /// Serde has already materialized the coordinate, click and submission defaults.
    pub fn normalized(mut self) -> Result<Self, HostError> {
        match &mut self {
            Self::Act(request) => match &mut request.action {
                ExternalAction::Update(value) => update(value)?,
                ExternalAction::Hold(spec) => match &mut spec.inputs {
                    // Owner checks the range after reservation and conflicting Hold release.
                    HeldGroup::Button { anchor, .. } => finite_point(anchor)?,
                    HeldGroup::Keys { keys: group, .. } => match group {
                        HeldKeys::One(names) => keys(names),
                        HeldKeys::Two(names) => keys(names),
                    },
                },
            },
            Self::Annotate(request) => shapes(&mut request.changes)?,
            _ => {}
        }
        Ok(self)
    }
}
