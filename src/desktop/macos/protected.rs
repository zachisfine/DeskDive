use super::{DesktopError, TextEntryEvidence};
use std::cell::RefCell;
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    static REVIEWED_FOCUS: RefCell<Option<TextEntryEvidence>>;
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) async fn with_reviewed_focus<T>(
    focus: TextEntryEvidence,
    action: impl Future<Output = T>,
) -> T {
    REVIEWED_FOCUS
        .scope(RefCell::new(Some(focus)), action)
        .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtectedEntryReason {
    SecureInput,
    Untrusted,
    SecureField,
    Unsupported,
    QueryFailed,
}

impl ProtectedEntryReason {
    pub fn evidence(self) -> TextEntryEvidence {
        match self {
            Self::SecureInput | Self::SecureField => TextEntryEvidence::Protected,
            _ => TextEntryEvidence::Unavailable,
        }
    }
}

#[derive(PartialEq)]
pub struct Foreground<T> {
    pub pid: i32,
    pub application: String,
    pub window_id: u32,
    pub window: T,
}

pub fn merge_focus<T: PartialEq>(
    before: Foreground<T>,
    system: Result<Option<T>, ProtectedEntryReason>,
    app: Result<Option<T>, ProtectedEntryReason>,
    after: Foreground<T>,
) -> TextEntryEvidence {
    use TextEntryEvidence::*;
    if before != after
        || before.pid <= 0
        || before.window_id == 0
        || before.application.trim().is_empty()
    {
        return Unavailable;
    }
    match (system, app) {
        (Err(ProtectedEntryReason::SecureField | ProtectedEntryReason::SecureInput), _)
        | (_, Err(ProtectedEntryReason::SecureField | ProtectedEntryReason::SecureInput)) => {
            Protected
        }
        (Err(reason), _) | (_, Err(reason)) => reason.evidence(),
        (Ok(Some(a)), Ok(Some(b))) if a == b => Clear,
        (Ok(None), Ok(None)) => UnknownFocus {
            application: before.application,
            window_id: before.window_id.to_string(),
        },
        _ => Unavailable,
    }
}

pub fn ax_attribute<T>(status: i32, value: Option<T>) -> Result<Option<T>, ProtectedEntryReason> {
    const ATTRIBUTE_UNSUPPORTED: i32 = -25205;
    const NO_VALUE: i32 = -25212;
    match (status, value) {
        (0, Some(value)) => Ok(Some(value)),
        (NO_VALUE, None) => Ok(None),
        (ATTRIBUTE_UNSUPPORTED, None) => Err(ProtectedEntryReason::Unsupported),
        _ => Err(ProtectedEntryReason::QueryFailed),
    }
}

// On macOS 27, AXFocusedApplication can return the app with NoValue
// when the app has no focused control.
pub fn ax_focused_application<T>(status: i32, value: Option<T>) -> Result<T, ProtectedEntryReason> {
    const NO_VALUE: i32 = -25212;
    match (status, value) {
        (0 | NO_VALUE, Some(value)) => Ok(value),
        _ => Err(ProtectedEntryReason::QueryFailed),
    }
}

pub fn check_trust(
    secure_input_enabled: bool,
    ax_trusted: bool,
) -> Result<(), ProtectedEntryReason> {
    use ProtectedEntryReason::*;
    if secure_input_enabled {
        return Err(SecureInput);
    }
    if !ax_trusted {
        return Err(Untrusted);
    }
    Ok(())
}

pub fn check_roles(
    focused_role: Option<&str>,
    focused_subrole: Result<Option<&str>, ProtectedEntryReason>,
) -> Result<(), ProtectedEntryReason> {
    use ProtectedEntryReason::*;
    if focused_role == Some("AXSecureTextField") || focused_subrole == Ok(Some("AXSecureTextField"))
    {
        return Err(SecureField);
    }
    if focused_role.is_none_or(|role| role.trim().is_empty()) {
        return Err(QueryFailed);
    }
    // AXSubrole alone is optional, including when a control doesn't implement it.
    match focused_subrole {
        Err(Unsupported) | Ok(None) => Ok(()),
        Ok(Some(role)) if !role.trim().is_empty() => Ok(()),
        _ => Err(QueryFailed),
    }
}

pub fn is_protected_key_down(key: &str, cmd_held: bool) -> bool {
    if cmd_held {
        return key.eq_ignore_ascii_case("v");
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => ch != '\0' && !ch.is_control(),
        _ => key.eq_ignore_ascii_case("space"),
    }
}

pub fn require_clear(evidence: TextEntryEvidence) -> Result<(), DesktopError> {
    let allowed = REVIEWED_FOCUS
        .try_with(|focus| {
            let mut original = focus.borrow_mut();
            if matches!(evidence, TextEntryEvidence::UnknownFocus { .. })
                && original.as_ref() == Some(&evidence)
            {
                return true;
            }
            // Even a subsequent return to the same window needs fresh assent.
            *original = None;
            false
        })
        .unwrap_or(evidence == TextEntryEvidence::Clear);
    if allowed {
        return Ok(());
    }
    let reason = match evidence {
        TextEntryEvidence::Clear => "FocusChanged",
        TextEntryEvidence::Protected => "Protected",
        TextEntryEvidence::UnknownFocus { .. } => "UnknownFocus",
        TextEntryEvidence::Unavailable => "Unavailable",
    };
    Err(DesktopError::Unavailable(format!(
        "Text entry blocked ({reason})"
    )))
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) async fn type_text<F: Future<Output = Result<TextEntryEvidence, DesktopError>>>(
    text: &str,
    mut probe: impl FnMut() -> F,
    mut post: impl FnMut(char) -> Result<(), DesktopError>,
) -> Result<(), DesktopError> {
    for ch in text.chars() {
        require_clear(probe().await?)?;
        post(ch)?;
    }
    Ok(())
}

pub(super) fn is_command(lower: &str) -> bool {
    matches!(lower, "cmd" | "command" | "meta" | "super" | "win")
}

pub(crate) async fn guard_key_down(
    key: &str,
    held: &[String],
    token: &CancellationToken,
    interrupted: &CancellationToken,
    probe: impl Future<Output = Result<TextEntryEvidence, DesktopError>>,
) -> Result<(), DesktopError> {
    let command = held.iter().any(|key| is_command(&key.to_ascii_lowercase()));
    if !is_protected_key_down(key, command) {
        return Ok(());
    }
    // Only the AX query may outlive cancellation. Check reviewed focus
    // on the applying task, where the task-local authorization lives.
    tokio::select! {
        biased;
        _ = token.cancelled() => Err(DesktopError::Cancelled),
        _ = interrupted.cancelled() => Err(DesktopError::Cancelled),
        evidence = probe => require_clear(evidence?),
    }
}

// Standalone integration tests inject synchronous, controllably blocked probes.
#[cfg(test)]
#[allow(dead_code)]
pub async fn before_key_down(
    key: &str,
    held: &[String],
    token: &CancellationToken,
    interrupted: &CancellationToken,
    probe: impl FnOnce() -> TextEntryEvidence + Send + 'static,
) -> Result<(), DesktopError> {
    guard_key_down(key, held, token, interrupted, async {
        tokio::task::spawn_blocking(probe)
            .await
            .map_err(|e| DesktopError::Backend(e.to_string()))
    })
    .await
}

/// Recording only blacks out on positive evidence. In particular the desktop
/// and applications without a focused AX element are normal recording targets.
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
pub fn is_protected_input_active() -> bool {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
    }
    // The recording thread polls every 150 ms. Always sample Carbon directly,
    // even if the previous AX field lookup never returned. Keep its last
    // positive result until a fresh probe completes.
    if unsafe { IsSecureEventInputEnabled() != 0 } {
        return true;
    }
    static SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static SECURE: AtomicBool = AtomicBool::new(false);
    if let Ok(guard) = SLOT.try_lock() {
        let (done, wait) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("AX recording".into())
            .spawn(move || {
                SECURE.store(secure_field(), Ordering::Release);
                drop(guard);
                let _ = done.send(());
            });
        let _ = wait.recv_timeout(std::time::Duration::from_millis(150));
    }
    SECURE.load(Ordering::Acquire) || unsafe { IsSecureEventInputEnabled() != 0 }
}

#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
fn secure_field() -> bool {
    use std::ffi::{CStr, c_char, c_void};
    type CFRef = *const c_void;
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateSystemWide() -> CFRef;
        fn AXUIElementGetTypeID() -> usize;
        fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
        fn AXUIElementCopyAttributeValue(element: CFRef, key: CFRef, value: *mut CFRef) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CFRef);
        fn CFGetTypeID(value: CFRef) -> usize;
        fn CFEqual(a: CFRef, b: CFRef) -> u8;
        fn CFStringCreateWithCString(
            allocator: CFRef,
            bytes: *const c_char,
            encoding: u32,
        ) -> CFRef;
    }

    // This module also builds standalone in the native macOS integration suite.
    struct OwnedCF(CFRef);
    impl Drop for OwnedCF {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) }
        }
    }

    impl OwnedCF {
        fn string(name: &CStr) -> Option<Self> {
            let value =
                unsafe { CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), 0x08000100) };
            (!value.is_null()).then(|| Self(value))
        }

        fn attribute(&self, name: &CStr) -> Option<Self> {
            let key = Self::string(name)?;
            let mut value = std::ptr::null();
            let status = unsafe { AXUIElementCopyAttributeValue(self.0, key.0, &mut value) };
            ax_attribute(status, (!value.is_null()).then(|| Self(value)))
                .ok()
                .flatten()
        }
    }

    unsafe {
        if AXIsProcessTrusted() == 0 {
            return false;
        }
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return false;
        }
        let system = OwnedCF(system);
        AXUIElementSetMessagingTimeout(system.0, 0.15);
        let Some(focused) = system
            .attribute(c"AXFocusedUIElement")
            .filter(|el| CFGetTypeID(el.0) == AXUIElementGetTypeID())
        else {
            return false;
        };
        AXUIElementSetMessagingTimeout(focused.0, 0.15);
        let Some(secure) = OwnedCF::string(c"AXSecureTextField") else {
            return false;
        };
        [c"AXRole", c"AXSubrole"].into_iter().any(|key| {
            focused
                .attribute(key)
                .is_some_and(|value| CFEqual(value.0, secure.0) != 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProtectedEntryReason::QueryFailed;

    #[test]
    fn only_focused_application_accepts_no_value_with_an_element() {
        for status in [0, -25212] {
            assert_eq!(ax_focused_application(status, Some(7)), Ok(7));
            assert_eq!(
                ax_focused_application::<i32>(status, None),
                Err(QueryFailed)
            );
        }
        for status in [-25205, -25204, -25211] {
            assert_eq!(ax_focused_application(status, Some(7)), Err(QueryFailed));
        }
        assert_eq!(ax_attribute(-25212, Some(7)), Err(QueryFailed));
    }
}
