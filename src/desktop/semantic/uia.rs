//! One bounded UIA request per windowless, supervised copy of DeskDive.
//! The parent never creates a COM object or waits for an apartment to exit.

#[cfg(windows)]
use std::process::ExitCode;
use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    control::EntryEvidenceRef,
    desktop::{
        DesktopError, EntryEvidence, EntryReason, EntrySource, EntryState, Rect, SemanticSnapshot,
        WindowIdentity,
        semantic::{SemanticNode, SemanticProvider, SnapshotBuilder, SnapshotLimits},
    },
    subprocess::{
        HelperConfig, HelperError, HelperKind, OsSupervisor, STATELESS_TIMEOUT, Supervisor,
    },
    surface::SurfaceBindingRef,
};

const HELPER_ARG: &str = "--deskdive-uia-helper";
const MAX_REQUEST: usize = 64 * 1024;
const MAX_REPLY: usize = 2 * 1024 * 1024;

// A host embedding the library might not dispatch the private helper switch.
// Only advertise UIA when the executable installed the pre-CLI handler.
static HELPER_EXE: OnceLock<PathBuf> = OnceLock::new();

#[derive(Serialize, Deserialize)]
#[serde(remote = "SnapshotLimits")]
struct Limits {
    nodes: usize,
    depth: usize,
    string_bytes: usize,
    timeout: Duration,
}

#[derive(Serialize, Deserialize)]
enum Query {
    FocusedEntry,
    Snapshot {
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: Vec<String>,
        #[serde(with = "Limits")]
        limits: SnapshotLimits,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Entry {
        window: WindowIdentity,
        protected: bool,
    },
    Snapshot(SemanticSnapshot),
    Unavailable(EntryReason),
}

impl Reply {
    fn into_entry(self, sampled_mono_us: u64) -> Result<EntryEvidence, DesktopError> {
        let (window, state, reason) = match self {
            Self::Entry { window, protected } => (
                Some(window),
                if protected {
                    EntryState::Protected
                } else {
                    EntryState::Clear
                },
                None,
            ),
            Self::Unavailable(reason) => (None, EntryState::Unavailable, Some(reason)),
            _ => return Err(transport_error(HelperError::Io)),
        };
        Ok(EntryEvidence {
            window,
            sample: EntryEvidenceRef {
                source: EntrySource::Uia,
                sampled_mono_us,
                state,
                reason,
            },
        })
    }
}

struct Client {
    executable: &'static PathBuf,
    clock_origin: Instant,
}

pub(super) fn provider(clock_origin: Instant) -> Option<Arc<dyn SemanticProvider>> {
    Some(Arc::new(Client {
        executable: HELPER_EXE.get()?,
        clock_origin,
    }))
}

fn transport_error(error: HelperError) -> DesktopError {
    match error {
        HelperError::ContainmentUnavailable => {
            DesktopError::Unavailable("helper_containment_unavailable".into())
        }
        // The coordinator backs off only the failed operation.
        _ => DesktopError::Backend(format!("UIA helper: {error:?}")),
    }
}

impl Client {
    async fn query(&self, mut query: Query) -> Result<(u64, Reply), DesktopError> {
        let started = Instant::now();
        let (kind, timeout) = match &query {
            Query::FocusedEntry => (HelperKind::SemanticEntry, STATELESS_TIMEOUT),
            Query::Snapshot { limits, .. } => (HelperKind::SemanticSnapshot, limits.timeout),
        };
        let mut config = HelperConfig::new(kind, self.executable.clone(), MAX_REQUEST, MAX_REPLY);
        config.args.push(HELPER_ARG.into());
        config.timeout = timeout;
        let helper = OsSupervisor
            .spawn(config, CancellationToken::new())
            .await
            .map_err(transport_error)?;
        if let Query::Snapshot { limits, .. } = &mut query {
            // Leave room for the bounded reply before the supervisor's hard stop.
            let remaining = timeout.saturating_sub(started.elapsed());
            limits.timeout = remaining - remaining / 10;
        }
        let request = serde_json::to_vec(&query).map_err(|_| transport_error(HelperError::Io))?;
        // A conservative local sampling epoch just before handoff. The child
        // measures only its own elapsed time. Never compare process Instants.
        let base_us = self.clock_origin.elapsed().as_micros() as u64;
        helper.send(request).await.map_err(transport_error)?;
        let bytes = helper.receive().await.map_err(transport_error)?;
        let (offset_us, reply): (u64, Reply) =
            serde_json::from_slice(&bytes).map_err(|_| transport_error(HelperError::Io))?;
        Ok((base_us.saturating_add(offset_us), reply))
    }
}

impl SemanticProvider for Client {
    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        Box::pin(async move {
            let (sampled_mono_us, reply) = self
                .query(Query::Snapshot {
                    binding,
                    topology_revision,
                    excluded_apps: excluded_apps.to_vec(),
                    limits,
                })
                .await?;
            match reply {
                Reply::Snapshot(mut sample) => {
                    sample.sampled_mono_us = sampled_mono_us;
                    Ok(sample)
                }
                Reply::Unavailable(reason) => Err(DesktopError::Unavailable(format!(
                    "UIA snapshot: {reason:?}"
                ))),
                _ => Err(transport_error(HelperError::Io)),
            }
        })
    }

    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        Box::pin(async move {
            let (sampled_mono_us, reply) = self.query(Query::FocusedEntry).await?;
            reply.into_entry(sampled_mono_us)
        })
    }
}

/// Call before CLI parsing, settings or runtime startup. Return the exit code
/// immediately for a helper, otherwise register this executable for the session.
#[cfg(windows)]
pub fn try_run_helper() -> Option<ExitCode> {
    if !std::env::args_os().skip(1).eq([HELPER_ARG]) {
        let _ = HELPER_EXE.set(std::env::current_exe().ok()?);
        return None;
    }
    Some(
        match serve(io::stdin().lock(), io::stdout().lock(), native::query) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
    )
}

fn serve(
    input: impl BufRead,
    mut output: impl Write,
    run: impl FnOnce(Query) -> (u64, Reply),
) -> io::Result<()> {
    let mut line = Vec::new();
    input
        .take((MAX_REQUEST + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let reply = run(serde_json::from_slice(&line)?);
    serde_json::to_writer(&mut output, &reply)?;
    output.write_all(b"\n")?;
    output.flush()
}

/// Unknown protection is an opaque leaf. Never ask the provider for a
/// potentially private name, even temporarily, before establishing clearance.
fn push_node(
    builder: &mut SnapshotBuilder,
    id: u32,
    parent: Option<u32>,
    password: Result<bool, EntryReason>,
    describe: impl FnOnce(&mut SnapshotBuilder) -> (String, Option<String>, Option<Rect>),
) -> bool {
    let (state, (role, name, bounds)) = match password {
        Ok(false) if builder.can_continue() => (EntryState::Clear, describe(builder)),
        Ok(true) => (EntryState::Protected, ("password".into(), None, None)),
        _ => (EntryState::Unavailable, ("unknown".into(), None, None)),
    };
    builder.push(
        SemanticNode {
            id,
            parent,
            role,
            name,
            bounds,
            protected: false,
        },
        state,
    ) && state == EntryState::Clear
}

#[cfg(windows)]
mod native {
    use super::*;
    use crate::desktop::win32;
    use windows::Win32::{
        Foundation::{E_ACCESSDENIED, HWND},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Variant::{VARIANT, VT_BOOL},
        },
        UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTreeWalker,
            UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId, UIA_E_NOTSUPPORTED,
            UIA_EditControlTypeId, UIA_HasKeyboardFocusPropertyId, UIA_IsPasswordPropertyId,
            UIA_PROPERTY_ID,
        },
    };

    fn reason(error: windows::core::Error) -> EntryReason {
        match error.code() {
            E_ACCESSDENIED => EntryReason::AccessDenied,
            code if code.0 as u32 == UIA_E_NOTSUPPORTED => EntryReason::Unsupported,
            _ => EntryReason::QueryFailed,
        }
    }

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    pub(super) fn query(request: Query) -> (u64, Reply) {
        let started = Instant::now();
        // All COM references die on this thread before CoUninitialize.
        if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            return (0, Reply::Unavailable(reason(error)));
        }
        let _apartment = Apartment;
        let uia: IUIAutomation =
            match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
                Ok(uia) => uia,
                Err(error) => return (0, Reply::Unavailable(reason(error))),
            };
        let sampled = started.elapsed().as_micros() as u64;
        let reply = match request {
            Query::FocusedEntry => focused_entry(&uia),
            Query::Snapshot {
                binding,
                topology_revision,
                excluded_apps,
                limits,
            } => snapshot(
                &uia,
                started,
                binding,
                topology_revision,
                &excluded_apps,
                limits,
            ),
        };
        (sampled, reply.unwrap_or_else(Reply::Unavailable))
    }

    fn snapshot(
        uia: &IUIAutomation,
        started: Instant,
        binding: SurfaceBindingRef,
        revision: u64,
        excluded_apps: &[String],
        mut limits: SnapshotLimits,
    ) -> Result<Reply, EntryReason> {
        let (hwnd, window) = win32::foreground_identity().ok_or(EntryReason::NoValue)?;
        if win32::excluded_class(hwnd, excluded_apps) {
            return Err(EntryReason::Excluded);
        }
        // Bound the JSON record even with worst-case escaping.
        limits.nodes = limits.nodes.min(4096);
        limits.string_bytes = limits.string_bytes.min(128 * 1024);
        limits.timeout = limits.timeout.saturating_sub(started.elapsed());
        let mut builder = SnapshotBuilder::new(
            binding,
            revision,
            window.clone(),
            excluded_apps,
            limits,
            started,
        )
        .map_err(|_| EntryReason::Excluded)?;
        if builder.can_continue() {
            let root = unsafe { uia.ElementFromHandle(HWND(hwnd)) }.map_err(reason)?;
            if builder.can_continue() {
                let walker = unsafe { uia.RawViewWalker() }.map_err(reason)?;
                traverse(uia, &walker, root, &mut builder);
            }
        }
        if !same_foreground(&window) {
            return Err(EntryReason::FocusChanged);
        }
        Ok(Reply::Snapshot(builder.finish()))
    }

    fn same_foreground(expected: &WindowIdentity) -> bool {
        win32::foreground_identity().is_some_and(|(_, now)| now == *expected)
    }

    fn boolean(
        uia: &IUIAutomation,
        element: &IUIAutomationElement,
        property: UIA_PROPERTY_ID,
        mut budget: impl FnMut() -> bool,
    ) -> Result<bool, EntryReason> {
        if !budget() {
            return Err(EntryReason::Timeout);
        }
        // ignoreDefaultValue must be true. Otherwise unsupported IsPassword
        // can be indistinguishable from a provider-supplied false.
        let value = unsafe { element.GetCurrentPropertyValueEx(property, true) }.map_err(reason)?;
        if !budget() {
            return Err(EntryReason::Timeout);
        }
        checked_boolean(uia, &value)
    }

    fn checked_boolean(uia: &IUIAutomation, value: &VARIANT) -> Result<bool, EntryReason> {
        if unsafe { uia.CheckNotSupported(value) }
            .map_err(reason)?
            .as_bool()
        {
            return Err(EntryReason::Unsupported);
        }
        if value.vt() != VT_BOOL {
            return Err(EntryReason::NoValue);
        }
        bool::try_from(value).map_err(reason)
    }

    fn focused_entry(uia: &IUIAutomation) -> Result<Reply, EntryReason> {
        let (_, window) = win32::foreground_identity().ok_or(EntryReason::NoValue)?;
        let focus = unsafe { uia.GetFocusedElement() }.map_err(reason)?;
        let protected = boolean(uia, &focus, UIA_IsPasswordPropertyId, || true)?;
        // Retain a positive finding even if subsequent focus checks would fail.
        if !protected {
            if !boolean(uia, &focus, UIA_HasKeyboardFocusPropertyId, || true)?
                || Some(unsafe { focus.CurrentProcessId() }.map_err(reason)? as u32)
                    != window.process_id
            {
                return Err(EntryReason::FocusChanged);
            }
            let current = unsafe { uia.GetFocusedElement() }.map_err(reason)?;
            if !unsafe { uia.CompareElements(&focus, &current) }
                .map_err(reason)?
                .as_bool()
                || !same_foreground(&window)
            {
                return Err(EntryReason::FocusChanged);
            }
        }
        Ok(Reply::Entry { window, protected })
    }

    fn describe(
        element: &IUIAutomationElement,
        builder: &mut SnapshotBuilder,
    ) -> (String, Option<String>, Option<Rect>) {
        // Bound conversion too. One extra UTF-16 unit lets SnapshotBuilder
        // detect an oversized string and truncate it at a UTF-8 boundary.
        let max = builder.limits.string_bytes + 1;
        let text = |s: windows::core::BSTR| String::from_utf16_lossy(&s[..s.len().min(max)]);
        let role = unsafe { element.CurrentLocalizedControlType() }
            .map(text)
            .unwrap_or_default();
        // Some providers put editable text in Name. Skip it for text-entry
        // controls and for controls whose type cannot be established.
        let name = if builder.can_continue()
            && let Ok(kind) = unsafe { element.CurrentControlType() }
            && kind != UIA_EditControlTypeId
            && kind != UIA_DocumentControlTypeId
            && kind != UIA_ComboBoxControlTypeId
            && builder.can_continue()
        {
            unsafe { element.CurrentName() }
                .ok()
                .map(text)
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let bounds = builder
            .can_continue()
            .then(|| unsafe { element.CurrentBoundingRectangle() }.ok())
            .flatten()
            .filter(|r| r.left < r.right && r.top < r.bottom)
            .map(|r| Rect {
                x: r.left,
                y: r.top,
                width: r.right.abs_diff(r.left),
                height: r.bottom.abs_diff(r.top),
            });
        (role, name, bounds)
    }

    fn neighbor(
        builder: &mut SnapshotBuilder,
        read: impl FnOnce() -> windows::core::Result<IUIAutomationElement>,
    ) -> Option<IUIAutomationElement> {
        if !builder.can_continue() {
            return None;
        }
        // A successful null interface (end of this branch) is Error::empty
        // in windows-rs. Actual failing HRESULTs mean incomplete traversal.
        read()
            .inspect_err(|error| builder.snapshot.truncated |= error.code().is_err())
            .ok()
    }

    fn traverse(
        uia: &IUIAutomation,
        walker: &IUIAutomationTreeWalker,
        mut element: IUIAutomationElement,
        builder: &mut SnapshotBuilder,
    ) {
        // Walk the raw tree parent-first. A filtered walker could skip a
        // protected ancestor. Keep only the current path, never a subtree.
        let mut parents: Vec<(IUIAutomationElement, u32)> = Vec::new();
        let mut id = 0;
        while builder.can_continue() {
            id += 1;
            let password = boolean(uia, &element, UIA_IsPasswordPropertyId, || {
                builder.can_continue()
            });
            builder.snapshot.truncated |= password.is_err();
            let parent = parents.last().map(|(_, id)| *id);
            if push_node(builder, id, parent, password, |b| describe(&element, b))
                && let Some(child) =
                    neighbor(builder, || unsafe { walker.GetFirstChildElement(&element) })
            {
                parents.push((element, id));
                element = child;
                continue;
            }
            loop {
                if parents.is_empty() || !builder.can_continue() {
                    return;
                }
                if let Some(next) = neighbor(builder, || unsafe {
                    walker.GetNextSiblingElement(&element)
                }) {
                    element = next;
                    break;
                }
                element = parents.pop().unwrap().0;
            }
        }
    }

    #[test]
    fn uia_sentinel_empty_and_coercible_integers_are_not_false() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .unwrap();
        let _apartment = Apartment;
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let unsupported = unsafe { uia.ReservedNotSupportedValue() }.unwrap();
        assert_eq!(
            checked_boolean(&uia, &unsupported.into()),
            Err(EntryReason::Unsupported)
        );
        for value in [VARIANT::default(), VARIANT::from(0i32)] {
            assert_eq!(checked_boolean(&uia, &value), Err(EntryReason::NoValue));
        }
        for value in [false, true] {
            assert_eq!(checked_boolean(&uia, &value.into()), Ok(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window() -> WindowIdentity {
        WindowIdentity {
            id: "0x42".into(),
            app: Some("editor.exe".into()),
            process_id: Some(7),
            lifetime: None,
        }
    }

    #[test]
    fn unsupported_failed_and_inaccessible_properties_never_verify_clear() {
        for reason in [
            EntryReason::Unsupported,
            EntryReason::AccessDenied,
            EntryReason::NoValue,
            EntryReason::QueryFailed,
            EntryReason::Timeout,
            EntryReason::FocusChanged,
        ] {
            let result = Reply::Unavailable(reason).into_entry(17).unwrap();
            assert_eq!(result.sample.state, EntryState::Unavailable);
            assert_eq!(result.sample.reason, Some(reason));
        }
        for (protected, expected) in [(true, EntryState::Protected), (false, EntryState::Clear)] {
            let reply = Reply::Entry {
                window: window(),
                protected,
            };
            let entry = reply.into_entry(27).unwrap();
            assert_eq!(entry.window, Some(window()));
            assert_eq!(entry.sample.state, expected);
            assert_eq!(entry.sample.sampled_mono_us, 27);
            assert_eq!(entry.sample.source, EntrySource::Uia);
        }
    }

    #[test]
    fn helper_serves_exactly_one_bounded_line_and_rejects_incomplete_input() {
        let mut input = serde_json::to_vec(&Query::FocusedEntry).unwrap();
        let mut output = Vec::new();
        assert!(serve(input.as_slice(), &mut output, |_| panic!()).is_err());
        let oversized = vec![b' '; MAX_REQUEST + 1];
        assert!(serve(oversized.as_slice(), &mut output, |_| panic!()).is_err());
        input.extend_from_slice(b"\nignored\n");
        serve(input.as_slice(), &mut output, |query| {
            assert!(matches!(query, Query::FocusedEntry));
            (91, Reply::Unavailable(EntryReason::Unsupported))
        })
        .unwrap();
        assert_eq!(output.pop(), Some(b'\n'));
        let (offset, reply): (u64, Reply) = serde_json::from_slice(&output).unwrap();
        assert_eq!(offset, 91);
        assert!(matches!(
            reply,
            Reply::Unavailable(EntryReason::Unsupported)
        ));
        // The unit test harness has no pre-CLI helper dispatcher.
        assert!(provider(Instant::now()).is_none());
    }

    #[test]
    fn snapshot_prunes_before_reading_private_metadata_and_preserves_marker_on_wire() {
        let mut tree = SnapshotBuilder::new(
            SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 2,
            },
            5,
            window(),
            &[],
            SnapshotLimits {
                nodes: 4,
                depth: 2,
                string_bytes: 29,
                timeout: STATELESS_TIMEOUT,
            },
            Instant::now(),
        )
        .unwrap();
        assert!(push_node(&mut tree, 1, None, Ok(false), |_| (
            "form".into(),
            None,
            None
        )));
        for (id, state) in [(2, Ok(true)), (3, Err(EntryReason::Unsupported))] {
            assert!(!push_node(&mut tree, id, Some(1), state, |_| panic!(
                "queried a private name"
            )));
        }
        assert!(!push_node(&mut tree, 4, Some(1), Ok(false), |_| {
            ("button".into(), Some("中文".into()), None)
        }));
        let wire = serde_json::to_vec(&Reply::Snapshot(tree.finish())).unwrap();
        let Reply::Snapshot(sample) = serde_json::from_slice(&wire).unwrap() else {
            panic!()
        };
        assert!(sample.truncated);
        assert!(sample.nodes[1].protected);
        assert!(!sample.nodes[2].protected);
        assert!(sample.nodes[1..3].iter().all(|node| node.name.is_none()));
        assert_eq!(sample.nodes[3].name.as_deref(), Some("中"));
        assert!(Reply::Snapshot(sample).into_entry(1).is_err());
    }
}
