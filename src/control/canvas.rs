use super::*;

pub(super) fn changes(update: &Update) -> Option<Vec<OverlayShape>> {
    Some(match update {
        Update::SceneDelta { changes, .. } => changes.clone(),
        Update::Ready(Action::Clear) => vec![],
        Update::Ready(Action::Circle { center, radius_px }) => vec![OverlayShape::Circle {
            center: *center,
            radius_px: *radius_px,
        }],
        Update::Ready(Action::Box { bounds }) => vec![OverlayShape::Box { bounds: *bounds }],
        Update::Ready(Action::Arrow { from, to }) => vec![OverlayShape::Arrow {
            from: *from,
            to: *to,
        }],
        Update::Ready(Action::Label { at, text }) => vec![OverlayShape::Label {
            at: *at,
            text: text.clone(),
        }],
        _ => return None,
    })
}

pub(super) fn point(p: NormPoint) -> bool {
    (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnotationOwner {
    Session,
    Client(crate::host::ClientId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnotationLifecycle {
    UntilCleared,
    ClearOnHover,
}

/// Retains the canvas reference rectangle across repaint and monitor changes.
/// Legacy scenes have neither a bound ObservationRef nor a topology revision.
#[derive(Clone, Debug, PartialEq)]
pub struct AnnotationLayer {
    pub owner: AnnotationOwner,
    pub source_observation: Option<crate::desktop::ObservationRef>,
    pub source_bounds: Rect,
    pub topology_revision: Option<u64>,
    pub shapes: Vec<OverlayShape>,
    pub lifecycle: AnnotationLifecycle,
}

pub(super) fn append(
    scene: &mut crate::overlay::Scene,
    mut changes: Vec<OverlayShape>,
    frame: &Observation,
) -> Result<(), ControlError> {
    if scene.shapes.is_empty() {
        scene.bounds = frame.bounds;
    } else if scene.bounds != frame.bounds {
        // A scene has one reference rectangle. Preserve each batch's pixel centers
        // when combining annotations from different captures.
        let desktop =
            crate::desktop::CoordinateMapper::new(frame.monitors.clone())?.bounds(None)?;
        rebase(&mut scene.shapes, scene.bounds, desktop)?;
        rebase(&mut changes, frame.bounds, desktop)?;
        scene.bounds = desktop;
    }
    scene.shapes.extend(changes);
    Ok(())
}

fn rebase(shapes: &mut [OverlayShape], source: Rect, target: Rect) -> Result<(), DesktopError> {
    if source == target {
        return Ok(());
    }
    let map = |point: &mut NormPoint| -> Result<(), DesktopError> {
        let (x, y) = point.to_pixel(source)?;
        *point = NormPoint::from_pixel(target, x, y)?;
        Ok(())
    };
    for shape in shapes {
        match shape {
            OverlayShape::Circle { center, .. } => map(center)?,
            OverlayShape::Arrow { from, to } => {
                map(from)?;
                map(to)?;
            }
            OverlayShape::Label { at, .. } => map(at)?,
            OverlayShape::Box { .. } => {} // Already in desktop pixels.
        }
    }
    Ok(())
}
