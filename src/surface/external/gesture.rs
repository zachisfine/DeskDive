use super::{SurfaceCapabilities, SurfaceGesture};
use crate::{
    control::{HeldGroup, HeldKeys},
    desktop::NormPoint,
};

/// Shared spelling for physical key identities. Never interpret literal Text.
pub(crate) fn normalize_key(key: &str) -> Option<String> {
    let lower = key.to_ascii_lowercase();
    let name = match lower.as_str() {
        "control" => "ctrl",
        "option" => "alt",
        "super" | "win" | "windows" | "command" | "cmd" => "meta",
        "esc" => "escape",
        "return" => "enter",
        "del" => "delete",
        "\x08" | "backspace" => "Backspace",
        "page_up" => "pageup",
        "page_down" => "pagedown",
        "arrowleft" => "left",
        "arrowright" => "right",
        "arrowup" => "up",
        "arrowdown" => "down",
        "ctrl" | "alt" | "shift" | "meta" | "fn" | "escape" | "enter" | "tab" | "space"
        | "delete" | "insert" | "home" | "end" | "capslock" | "pageup" | "pagedown" | "up"
        | "down" | "left" | "right" => return Some(lower),
        name if name.chars().count() == 1
            && !name.contains(char::is_control)
            && !name.trim().is_empty() =>
        {
            return Some(lower);
        }
        name => {
            let n = name.strip_prefix('f')?.parse::<u8>().ok()?;
            return (1..=24).contains(&n).then(|| format!("f{n}"));
        }
    };
    Some(name.to_owned())
}

fn modifier(key: &str) -> bool {
    matches!(key, "ctrl" | "alt" | "shift" | "meta" | "fn")
}

fn valid_chord(chord: &[String]) -> bool {
    let Some((key, mods)) = chord.split_last() else {
        return false;
    };
    let Some(key) = normalize_key(key) else {
        return false;
    };
    let mut seen = Vec::new();
    for name in mods {
        let Some(name) = normalize_key(name) else {
            return false;
        };
        if !modifier(&name) || name == key || seen.contains(&name) {
            return false;
        }
        seen.push(name);
    }
    true
}

pub(crate) fn valid_hold(group: &HeldGroup) -> bool {
    match group {
        HeldGroup::Button { anchor, .. } => point(*anchor),
        HeldGroup::Keys { keys, .. } => {
            let ordinary = |key: &str| normalize_key(key).filter(|s| !modifier(s));
            match keys {
                HeldKeys::One([a]) => ordinary(a).is_some(),
                HeldKeys::Two([a, b]) => {
                    matches!((ordinary(a), ordinary(b)), (Some(a), Some(b)) if a != b)
                }
            }
        }
    }
}

fn point(p: NormPoint) -> bool {
    (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)
}

pub(super) fn permitted(gesture: &SurfaceGesture, caps: &SurfaceCapabilities) -> bool {
    let set = caps.gestures;
    match gesture {
        SurfaceGesture::Move { point: p } => set.r#move && point(*p),
        SurfaceGesture::Click {
            point: p, count, ..
        } => set.click && *count != 0 && point(*p),
        SurfaceGesture::Drag { from, to, .. } => set.drag && point(*from) && point(*to),
        SurfaceGesture::Scroll { target, delta } => {
            set.scroll && point(*target) && *delta != 0 && (-20..=20).contains(delta)
        }
        SurfaceGesture::Key { chord } => set.key && valid_chord(chord),
        SurfaceGesture::Hold(hold) => {
            set.hold && hold.duration_ms.get() <= caps.max_hold_ms && valid_hold(&hold.inputs)
        }
        SurfaceGesture::Text(text) => set.text && !text.is_empty(),
    }
}
