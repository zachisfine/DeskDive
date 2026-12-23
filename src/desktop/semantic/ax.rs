//! macOS Accessibility acquisition outside the capture path.
use super::*;
use crate::{
    control::EntryEvidenceRef,
    desktop::{
        TextEntryEvidence,
        macos::{
            accessibility,
            protected::{self, ProtectedEntryReason},
            screens,
        },
    },
    subprocess::HelperKind,
};
use std::{collections::VecDeque, ffi::CStr, sync::LazyLock};
use tokio::sync::oneshot;

pub(super) fn provider(clock_origin: Instant) -> Option<Arc<dyn SemanticProvider>> {
    accessibility::trusted().then(|| Arc::new(Ax(clock_origin)) as Arc<dyn SemanticProvider>)
}

struct Ax(Instant);

// Capacity owns deadlines and restart backoff. The native thread owns the slot
// until it actually exits, even after cancellation, session teardown or timeout.
// A permanently blocked AX call therefore costs one thread process-wide, never
// a Tokio blocking-pool thread or a succession of abandoned replacement workers.
static SNAPSHOT: Mutex<()> = Mutex::const_new(());
static ENTRY: Mutex<()> = Mutex::const_new(());

// This is the escalation boundary for a supervised SemanticSnapshot / SemanticEntry
// helper if the Aqua permanent-hang test fails. No CF objects cross this boundary.
async fn native<T: Send + 'static>(
    slot: &'static Mutex<()>,
    kind: HelperKind,
    query: impl FnOnce() -> Result<T, DesktopError> + Send + 'static,
) -> Result<T, DesktopError> {
    let guard = slot
        .try_lock()
        .map_err(|_| DesktopError::Unavailable("AX worker busy".into()))?;
    let (reply, result) = oneshot::channel();
    std::thread::Builder::new()
        .name(format!("AX {kind:?}"))
        .spawn(move || {
            let sample = query();
            drop(guard);
            let _ = reply.send(sample);
        })
        .map_err(|e| DesktopError::Backend(e.to_string()))?;
    result
        .await
        .map_err(|_| DesktopError::Backend("AX worker stopped".into()))?
}

// Existing admission, per-character and per-key probes bypass the coordinator.
// Give them the same bounded execution and never convert a failure into NoValue.
pub(in crate::desktop) async fn text_entry(apps: &[String]) -> TextEntryEvidence {
    static DRIVER: LazyLock<Capacity> = LazyLock::new(Capacity::default);
    let bundle = !apps.is_empty();
    let evidence = DRIVER
        .run(STATELESS_TIMEOUT, || {
            Box::pin(native(&ENTRY, HelperKind::SemanticEntry, move || {
                Ok(accessibility::entry(bundle)
                    .map(|(evidence, _)| evidence)
                    .unwrap_or_else(ProtectedEntryReason::evidence))
            }))
        })
        .await
        .unwrap_or(TextEntryEvidence::Unavailable);
    if let TextEntryEvidence::UnknownFocus { application, .. } = &evidence
        && app_excluded(apps, || Some(application))
    {
        return TextEntryEvidence::Unavailable;
    }
    evidence
}

fn evidence(
    sampled_mono_us: u64,
    result: Result<(TextEntryEvidence, WindowIdentity), ProtectedEntryReason>,
) -> EntryEvidence {
    let (value, window, source, failure) = match result {
        Ok((value, window)) => (
            value,
            Some(window),
            EntrySource::Ax,
            EntryReason::QueryFailed,
        ),
        Err(reason) => (
            reason.evidence(),
            None,
            if reason == ProtectedEntryReason::SecureInput {
                EntrySource::SecureInput
            } else {
                EntrySource::Ax
            },
            if reason == ProtectedEntryReason::Untrusted {
                EntryReason::AccessDenied
            } else {
                EntryReason::QueryFailed
            },
        ),
    };
    let (state, reason) = match value {
        TextEntryEvidence::Clear => (EntryState::Clear, None),
        TextEntryEvidence::Protected => (EntryState::Protected, None),
        TextEntryEvidence::UnknownFocus { .. } => {
            (EntryState::UnknownFocus, Some(EntryReason::NoValue))
        }
        TextEntryEvidence::Unavailable => (EntryState::Unavailable, Some(failure)),
    };
    EntryEvidence {
        window,
        sample: EntryEvidenceRef {
            sampled_mono_us,
            source,
            state,
            reason,
        },
    }
}

impl SemanticProvider for Ax {
    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        let origin = self.0;
        Box::pin(native(&ENTRY, HelperKind::SemanticEntry, move || {
            Ok(evidence(
                origin.elapsed().as_micros() as u64,
                accessibility::entry(false),
            ))
        }))
    }

    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        mut limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        let origin = self.0;
        let apps = excluded_apps.to_vec();
        let started = Instant::now();
        Box::pin(native(&SNAPSHOT, HelperKind::SemanticSnapshot, move || {
            let displays = screens()?;
            let (window, root) = accessibility::root(&displays, !apps.is_empty())
                .map_err(|_| DesktopError::Unavailable("AX focused window unavailable".into()))?;
            limits.timeout = limits.timeout.saturating_sub(started.elapsed());
            let builder =
                SnapshotBuilder::new(binding, topology_revision, window, &apps, limits, origin)?;
            let snapshot = traverse(builder, root);
            accessibility::check_trust()
                .map_err(|_| DesktopError::Unavailable("AX protection changed".into()))?;
            Ok(snapshot)
        }))
    }
}

pub(in crate::desktop) trait Element: Sized {
    fn string(&self, name: &CStr) -> Result<Option<String>, ProtectedEntryReason>;
    fn bounds(&self, can_continue: impl FnOnce() -> bool) -> Option<Rect>;
    fn children(
        &self,
        limit: usize,
        can_continue: impl FnMut() -> bool,
    ) -> Result<Vec<Self>, ProtectedEntryReason>;
}

fn traverse(mut tree: SnapshotBuilder, root: impl Element) -> SemanticSnapshot {
    use ProtectedEntryReason::{SecureField, Unsupported};
    let mut queue = VecDeque::from([(None, root)]);
    while let Some((parent, element)) = queue.pop_front() {
        if !tree.can_continue() {
            break;
        }
        let Ok(Some(role)) = element.string(c"AXRole") else {
            tree.snapshot.truncated = true;
            continue;
        };
        if !tree.can_continue() {
            break;
        }
        let subrole = element.string(c"AXSubrole");
        let state = match protected::check_roles(
            Some(&role),
            subrole.as_ref().map(|s| s.as_deref()).map_err(|e| *e),
        ) {
            Ok(()) => EntryState::Clear,
            Err(SecureField) => EntryState::Protected,
            Err(_) => {
                tree.snapshot.truncated = true;
                continue;
            }
        };
        // Protection precedes even requesting a title. AXValue is never a
        // name fallback, including for apparently ordinary text controls.
        let name = if state == EntryState::Clear
            && role.len() < tree.limits.string_bytes
            && tree.can_continue()
        {
            match element.string(c"AXTitle") {
                Ok(name) => name,
                Err(Unsupported) => None,
                Err(_) => {
                    tree.snapshot.truncated = true;
                    None
                }
            }
        } else {
            None
        };
        if !tree.can_continue() {
            break;
        }
        let id = tree.snapshot.nodes.len() as u32;
        let node = SemanticNode {
            id,
            parent,
            role,
            protected: state == EntryState::Protected,
            name,
            bounds: element.bounds(|| tree.can_continue()),
        };
        if !tree.push(node, state) {
            continue;
        }
        let remaining = tree.limits.nodes - tree.snapshot.nodes.len() - queue.len();
        if remaining == 0 {
            tree.snapshot.truncated = true;
            continue;
        }
        match element.children(remaining, || tree.can_continue()) {
            Ok(children) => queue.extend(children.into_iter().map(|child| (Some(id), child))),
            Err(_) => tree.snapshot.truncated = true,
        }
    }
    tree.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use protected::Foreground;

    const LIMITS: SnapshotLimits = SnapshotLimits {
        nodes: 8,
        depth: 3,
        string_bytes: 256,
        timeout: STATELESS_TIMEOUT,
    };

    fn window() -> WindowIdentity {
        WindowIdentity {
            id: "42".into(),
            app: Some("editor".into()),
            process_id: Some(7),
            lifetime: None,
        }
    }

    fn builder(limits: SnapshotLimits) -> SnapshotBuilder {
        SnapshotBuilder::new(
            SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 1,
            },
            3,
            window(),
            &[],
            limits,
            Instant::now() - Duration::from_millis(5),
        )
        .unwrap()
    }

    #[derive(Clone, Copy)]
    enum Item {
        Window,
        Password,
        Broken,
        Field,
    }

    impl Element for Item {
        fn string(&self, name: &CStr) -> Result<Option<String>, ProtectedEntryReason> {
            let value = match name.to_bytes() {
                b"AXRole" => {
                    if matches!(self, Self::Window) {
                        "AXWindow"
                    } else {
                        "AXTextField"
                    }
                }
                b"AXSubrole" => match self {
                    Self::Password => "AXSecureTextField",
                    Self::Broken => return Err(ProtectedEntryReason::QueryFailed),
                    _ => return Err(ProtectedEntryReason::Unsupported),
                },
                b"AXTitle" => match self {
                    Self::Window => "中文",
                    Self::Field => "Address",
                    _ => panic!("requested a protected or unverified name"),
                },
                _ => panic!("unexpected attribute {name:?}"),
            };
            Ok(Some(value.into()))
        }

        fn bounds(&self, _: impl FnOnce() -> bool) -> Option<Rect> {
            None
        }

        fn children(
            &self,
            limit: usize,
            _: impl FnMut() -> bool,
        ) -> Result<Vec<Self>, ProtectedEntryReason> {
            match self {
                Self::Window => Ok([Self::Password, Self::Broken, Self::Field]
                    .into_iter()
                    .take(limit)
                    .collect()),
                Self::Field => Ok(Vec::new()),
                _ => panic!("descended into a protected or unverified control"),
            }
        }
    }

    #[test]
    fn never_requests_protected_names_children_or_editable_values() {
        let sample = traverse(builder(LIMITS), Item::Window);
        assert!(sample.truncated); // Failed subrole omitted the unverified subtree.
        assert_eq!(sample.nodes.len(), 3);
        assert!(sample.nodes[1].protected);
        assert!(sample.nodes[1].name.is_none());
        assert_eq!(sample.nodes[2].parent, Some(sample.nodes[0].id));
        assert_eq!(sample.nodes[2].name.as_deref(), Some("Address"));
    }

    #[tokio::test(start_paused = true)]
    async fn traversal_obeys_all_four_budgets() {
        for (limits, count) in [
            (SnapshotLimits { nodes: 2, ..LIMITS }, 2),
            (SnapshotLimits { depth: 0, ..LIMITS }, 1),
            (
                SnapshotLimits {
                    string_bytes: 0,
                    ..LIMITS
                },
                0,
            ),
        ] {
            let sample = traverse(builder(limits), Item::Window);
            assert!(sample.truncated);
            assert_eq!(sample.nodes.len(), count);
        }
        let sample = traverse(
            builder(SnapshotLimits {
                string_bytes: 11,
                ..LIMITS
            }),
            Item::Window,
        );
        assert!(sample.truncated);
        assert_eq!(sample.nodes[0].name.as_deref(), Some("中"));
        let tree = builder(LIMITS);
        tokio::time::advance(LIMITS.timeout).await;
        let sample = traverse(tree, Item::Window);
        assert!(sample.truncated && sample.nodes.is_empty());
        assert_eq!(sample.sampled_mono_us, 5000);
    }

    #[test]
    fn only_dual_no_value_in_a_stable_window_allows_unknown_focus() {
        let focus = |window_id| Foreground {
            pid: 7,
            application: "editor".into(),
            window_id,
            window: 42,
        };
        let none = protected::ax_attribute::<i32>(-25212, None);
        let result = |app, id| {
            let value = protected::merge_focus(focus(42), none, app, focus(id));
            evidence(5, Ok((value, window()))).sample
        };
        assert_eq!(result(none, 42).state, EntryState::UnknownFocus);
        assert_eq!(result(none, 42).reason, Some(EntryReason::NoValue));
        for sample in [
            result(none, 43),
            result(Ok(Some(1)), 42),
            result(protected::ax_attribute(-25212, Some(1)), 42),
            evidence(5, Err(ProtectedEntryReason::Untrusted)).sample,
            evidence(5, Err(ProtectedEntryReason::QueryFailed)).sample,
        ] {
            assert_eq!(sample.state, EntryState::Unavailable);
            assert_ne!(sample.reason, Some(EntryReason::NoValue));
        }
        let secure = evidence(5, Err(ProtectedEntryReason::SecureInput)).sample;
        assert_eq!(secure.source, EntrySource::SecureInput);
        assert_eq!(secure.state, EntryState::Protected);
    }

    #[tokio::test]
    async fn timed_out_traversal_keeps_its_slot_and_entry_remains_available() {
        let traversal = Capacity::default();
        let (resume, blocked) = std::sync::mpsc::channel();
        let (started, ready) = oneshot::channel();
        let stalled = traversal.run(STATELESS_TIMEOUT, || {
            Box::pin(native(&SNAPSHOT, HelperKind::SemanticSnapshot, move || {
                let _ = started.send(());
                blocked.recv().unwrap();
                Ok(1)
            }))
        });
        tokio::pin!(stalled);
        assert!(futures::poll!(&mut stalled).is_pending());
        ready.await.unwrap();
        assert_eq!(
            native(&ENTRY, HelperKind::SemanticEntry, || Ok(2))
                .await
                .unwrap(),
            2
        );
        assert!(matches!(stalled.await, Err(DesktopError::Unavailable(_))));
        assert!(
            traversal
                .run::<()>(STATELESS_TIMEOUT, || panic!("missing backoff"))
                .await
                .is_err()
        );
        assert!(
            native(&SNAPSHOT, HelperKind::SemanticSnapshot, || Ok(3))
                .await
                .is_err()
        );
        resume.send(()).unwrap();
        drop(SNAPSHOT.lock().await);
        assert_eq!(
            native(&SNAPSHOT, HelperKind::SemanticSnapshot, || Ok(4))
                .await
                .unwrap(),
            4
        );
    }
}
