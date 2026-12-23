//! Snapshot traversal and focused-entry checks have independent budgets and capacity.
use std::{collections::HashMap, sync::Arc, time::Duration};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::{sync::Mutex, time::Instant};

use super::{DesktopError, Rect, WindowIdentity};
use crate::{
    decimal,
    subprocess::STATELESS_TIMEOUT,
    surface::{SurfaceBinding, SurfaceBindingRef, SurfaceKind},
};

#[cfg(all(target_os = "linux", any(feature = "tray", feature = "wayland")))]
pub mod atspi;
#[cfg(target_os = "macos")]
pub mod ax;
#[cfg(target_os = "windows")]
pub mod uia;

/// Construct once per Session. Only an available provider may be advertised.
/// Each platform owns its runtime checks and uses the Session's monotonic origin.
pub fn platform(clock_origin: Instant) -> Option<SemanticCoordinator> {
    #[cfg(all(target_os = "linux", any(feature = "tray", feature = "wayland")))]
    use atspi::provider;
    #[cfg(target_os = "macos")]
    use ax::provider;
    #[cfg(target_os = "windows")]
    use uia::provider;
    #[cfg(all(target_os = "linux", not(any(feature = "tray", feature = "wayland"))))]
    fn provider(_: Instant) -> Option<Arc<dyn SemanticProvider>> {
        None
    }
    provider(clock_origin).map(SemanticCoordinator::new)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    Clear,
    Protected,
    UnknownFocus,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntrySource {
    Uia,
    Ax,
    AtSpi,
    SecureInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryReason {
    Unsupported,
    AccessDenied,
    Timeout,
    QueryFailed,
    NoValue,
    FocusChanged,
    Excluded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryEvidence {
    pub window: Option<WindowIdentity>,
    pub sample: crate::control::EntryEvidenceRef,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticNode {
    pub id: u32,
    pub parent: Option<u32>,
    pub role: String,
    /// Required on the helper wire. A protected node is always a nameless leaf.
    pub protected: bool,
    pub name: Option<String>,
    pub bounds: Option<Rect>,
}

impl std::fmt::Debug for SemanticNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SemanticNode")
            .field("protected", &self.protected)
            .finish_non_exhaustive()
    }
}

/// Sampled independently of image capture. Contains no editable value or image ID.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticSnapshot {
    pub binding: SurfaceBindingRef,
    #[serde(with = "decimal")]
    pub sampled_mono_us: u64,
    #[serde(with = "decimal")]
    pub topology_revision: u64,
    pub window: WindowIdentity,
    pub nodes: Vec<SemanticNode>,
    pub truncated: bool,
}

impl std::fmt::Debug for SemanticSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SemanticSnapshot")
            .field("nodes", &self.nodes.len())
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SnapshotLimits {
    pub nodes: usize,
    /// Root depth is zero.
    pub depth: usize,
    /// Total UTF-8 bytes across node roles and names.
    pub string_bytes: usize,
    pub timeout: Duration,
}

/// Adapters must yield during native calls, use independent workers for the
/// two methods and apply protection before returning flat snapshot nodes.
/// Check application identity before traversal. Determine protection before
/// reading a name and descend only when SnapshotBuilder::push permits it.
pub trait SemanticProvider: Send + Sync {
    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>>;
    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>>;
}

/// Use the native application identifier, never the window title or a substring.
/// The probe is lazy so the default policy adds no platform calls.
pub fn app_excluded<S: AsRef<str>>(
    excluded_apps: &[String],
    identify: impl FnOnce() -> Option<S>,
) -> bool {
    if excluded_apps.is_empty() {
        return false;
    }
    let Some(app) = identify() else {
        return true;
    };
    let id = app.as_ref().trim().to_lowercase();
    id.is_empty()
        || excluded_apps
            .iter()
            .any(|entry| entry.trim().to_lowercase() == id)
}

/// Parent-first traversal. Only non-protected nodes can become parents.
/// Adapters should check the budget before each native call and never request
/// an editable value, even when a provider offers one as a name fallback.
pub struct SnapshotBuilder {
    snapshot: SemanticSnapshot,
    limits: SnapshotLimits,
    started: Instant,
    depths: HashMap<u32, Option<usize>>,
}

impl SnapshotBuilder {
    /// Sample independently of visual capture using a local monotonic origin.
    pub fn new(
        binding: SurfaceBindingRef,
        topology_revision: u64,
        window: WindowIdentity,
        excluded_apps: &[String],
        limits: SnapshotLimits,
        clock_origin: Instant,
    ) -> Result<Self, DesktopError> {
        let started = Instant::now();
        let sample = SemanticSnapshot {
            binding,
            topology_revision,
            sampled_mono_us: started.duration_since(clock_origin).as_micros() as u64,
            window,
            nodes: Vec::new(),
            truncated: false,
        };
        Self::begin(sample, excluded_apps, limits, started)
    }

    fn begin(
        snapshot: SemanticSnapshot,
        excluded_apps: &[String],
        limits: SnapshotLimits,
        started: Instant,
    ) -> Result<Self, DesktopError> {
        if app_excluded(excluded_apps, || snapshot.window.app.as_deref()) {
            return Err(DesktopError::Unavailable("Application excluded".into()));
        }
        Ok(Self {
            snapshot,
            limits,
            started,
            depths: HashMap::new(),
        })
    }

    pub fn can_continue(&mut self) -> bool {
        if self.started.elapsed() >= self.limits.timeout
            || self.snapshot.nodes.len() >= self.limits.nodes
            || self.limits.string_bytes == 0
        {
            self.snapshot.truncated = true;
            return false;
        }
        true
    }

    /// Returns whether the adapter may descend into this node. A protected
    /// control keeps only its structural metadata, even if a name was supplied.
    pub fn push(&mut self, mut node: SemanticNode, state: EntryState) -> bool {
        node.protected |= state == EntryState::Protected;
        self.push_flat(node)
    }

    fn push_flat(&mut self, mut node: SemanticNode) -> bool {
        if !self.can_continue() || self.depths.contains_key(&node.id) {
            return false;
        }
        let depth = match node.parent {
            None => 0,
            Some(id) => match self.depths.get(&id) {
                Some(Some(depth)) => depth + 1,
                _ => return false,
            },
        };
        if depth > self.limits.depth {
            self.snapshot.truncated = true;
            return false;
        }
        let protected = node.protected;
        if protected {
            node.name = None;
        }
        for text in std::iter::once(&mut node.role).chain(&mut node.name) {
            if text.len() > self.limits.string_bytes {
                let mut end = self.limits.string_bytes;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                // Do not retain the oversized provider allocation.
                *text = text[..end].to_owned();
                self.snapshot.truncated = true;
            }
            self.limits.string_bytes -= text.len();
        }
        self.depths.insert(node.id, (!protected).then_some(depth));
        self.snapshot.nodes.push(node);
        if !protected && depth == self.limits.depth {
            self.snapshot.truncated = true;
            return false;
        }
        self.can_continue() && !protected
    }

    pub fn finish(mut self) -> SemanticSnapshot {
        self.snapshot.truncated |= self.started.elapsed() >= self.limits.timeout;
        self.snapshot
    }
}

/// A crash or hang disables just the affected operation. A successful probe
/// resets the delay. No provider state, credentials or request data are kept.
#[derive(Default)]
pub struct RestartBackoff {
    retry_at: Option<Instant>,
    failures: u32,
}

impl RestartBackoff {
    pub fn ready(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|retry| now >= retry)
    }

    pub fn failed(&mut self, now: Instant) {
        // From one stateless deadline up to four seconds.
        self.retry_at = Some(now + STATELESS_TIMEOUT * (1 << self.failures));
        self.failures = (self.failures + 1).min(4);
    }

    pub fn healthy(&mut self) {
        *self = Self::default();
    }
}

/// A separate slot and restart schedule per operation. Never queue an entry
/// check behind a traversal or hold an Owner lock while the adapter runs.
#[derive(Default)]
struct Capacity(Mutex<RestartBackoff>);

impl Capacity {
    async fn run<'a, T>(
        &self,
        timeout: Duration,
        query: impl FnOnce() -> BoxFuture<'a, Result<T, DesktopError>>,
    ) -> Result<T, DesktopError> {
        let mut health = self
            .0
            .try_lock()
            .map_err(|_| DesktopError::Unavailable("Semantic helper busy".into()))?;
        if !health.ready(Instant::now()) {
            return Err(DesktopError::Unavailable(
                "Semantic helper restarting".into(),
            ));
        }
        match tokio::time::timeout(timeout, query()).await {
            Ok(Ok(result)) => {
                health.healthy();
                Ok(result)
            }
            Ok(Err(error)) => {
                if matches!(error, DesktopError::Backend(_)) {
                    health.failed(Instant::now());
                }
                Err(error)
            }
            Err(_) => {
                health.failed(Instant::now());
                Err(DesktopError::Unavailable(
                    "Semantic helper timed out".into(),
                ))
            }
        }
    }
}

pub struct SemanticCoordinator {
    provider: Arc<dyn SemanticProvider>,
    traversal: Capacity,
    entry: Capacity,
}

impl SemanticCoordinator {
    pub fn new(provider: Arc<dyn SemanticProvider>) -> Self {
        Self {
            provider,
            traversal: Capacity::default(),
            entry: Capacity::default(),
        }
    }

    /// Only image requests return None to continue on the visual path.
    /// A semantic-only failure is terminal. No image, ID or ACK is produced.
    pub async fn semantic_only(
        &self,
        include_image: bool,
        binding: SurfaceBinding,
        topology_revision: u64,
        excluded_apps: &[String],
        limits: SnapshotLimits,
    ) -> Result<Option<SemanticSnapshot>, DesktopError> {
        if include_image {
            return Ok(None);
        }
        if binding.kind != SurfaceKind::Native {
            return Err(DesktopError::Unavailable(
                "Native semantics unavailable".into(),
            ));
        }
        self.snapshot(binding.reference, topology_revision, excluded_apps, limits)
            .await
            .map(Some)
    }
}

impl SemanticProvider for SemanticCoordinator {
    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        Box::pin(async move {
            let started = Instant::now();
            let mut sample = self
                .traversal
                .run(limits.timeout, || {
                    self.provider
                        .snapshot(binding, topology_revision, excluded_apps, limits)
                })
                .await?;
            if sample.binding != binding || sample.topology_revision != topology_revision {
                return Err(DesktopError::Unavailable("Semantic binding changed".into()));
            }
            // Recheck the returned identity and limits at the helper boundary.
            // Keep the native sampling time, never stamp completion as sampling.
            let nodes = std::mem::take(&mut sample.nodes);
            let mut builder = SnapshotBuilder::begin(sample, excluded_apps, limits, started)?;
            for node in nodes {
                if !builder.can_continue() {
                    break;
                }
                // A flattened helper reply can still contain a forbidden name
                // or descendants. Never downgrade a marker during revalidation.
                builder.push_flat(node);
            }
            Ok(builder.finish())
        })
    }

    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        Box::pin(
            self.entry
                .run(STATELESS_TIMEOUT, || self.provider.focused_entry()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::EntryEvidenceRef;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BINDING: SurfaceBindingRef = SurfaceBindingRef {
        surface_id: 7,
        binding_generation: 3,
    };
    const LIMITS: SnapshotLimits = SnapshotLimits {
        nodes: 8,
        depth: 4,
        string_bytes: 128,
        timeout: STATELESS_TIMEOUT,
    };

    fn window(app: Option<&str>) -> WindowIdentity {
        WindowIdentity {
            id: "42".into(),
            app: app.map(str::to_owned),
            process_id: Some(1),
            lifetime: None,
        }
    }

    fn builder(limits: SnapshotLimits) -> SnapshotBuilder {
        SnapshotBuilder::new(
            BINDING,
            8,
            window(Some("editor")),
            &[],
            limits,
            Instant::now() - Duration::from_millis(5),
        )
        .unwrap()
    }

    fn node(id: u32, parent: Option<u32>, name: &str) -> SemanticNode {
        SemanticNode {
            id,
            parent,
            role: "text".into(),
            protected: false,
            name: Some(name.into()),
            bounds: None,
        }
    }

    #[test]
    fn bounds_nodes_depth_and_utf8_across_the_tree() {
        let mut tree = builder(SnapshotLimits { nodes: 1, ..LIMITS });
        tree.push(node(1, None, "first"), EntryState::Clear);
        assert!(!tree.push(node(2, None, "second"), EntryState::Clear));
        let snapshot = tree.finish();
        assert!(snapshot.truncated);
        assert_eq!(snapshot.nodes.len(), 1);

        let mut tree = builder(SnapshotLimits { depth: 1, ..LIMITS });
        assert!(tree.push(node(1, None, "root"), EntryState::Clear));
        assert!(!tree.push(node(2, Some(1), "child"), EntryState::Clear));
        assert!(!tree.push(node(3, Some(2), "hidden"), EntryState::Clear));
        let snapshot = tree.finish();
        assert!(snapshot.truncated);
        assert_eq!(snapshot.nodes.len(), 2);

        let mut tree = builder(SnapshotLimits {
            string_bytes: 13,
            ..LIMITS
        });
        tree.push(node(1, None, "a"), EntryState::Clear);
        tree.push(node(2, Some(1), "中文"), EntryState::Clear);
        let snapshot = tree.finish();
        assert!(snapshot.truncated);
        assert_eq!(snapshot.nodes[1].name.as_deref(), Some("中"));
    }

    #[tokio::test(start_paused = true)]
    async fn time_budget_returns_only_earlier_nodes() {
        let mut tree = builder(LIMITS);
        tree.push(node(1, None, "first"), EntryState::Clear);
        tokio::time::advance(LIMITS.timeout).await;
        assert!(!tree.push(node(2, None, "late"), EntryState::Clear));
        let snapshot = tree.finish();
        assert_eq!(snapshot.sampled_mono_us, 5000);
        assert!(snapshot.truncated);
        assert_eq!(snapshot.nodes.len(), 1);
    }

    #[test]
    fn protected_subtree_is_suppressed_even_if_traversal_continues() {
        let mut tree = builder(LIMITS);
        tree.push(node(1, None, "form"), EntryState::Clear);
        assert!(!tree.push(node(2, Some(1), "protected name"), EntryState::Protected));
        assert!(!tree.push(node(3, Some(2), "editable value"), EntryState::Clear));
        assert!(!tree.push(node(4, Some(3), "descendant"), EntryState::Clear));
        tree.push(node(5, Some(1), "submit"), EntryState::Clear);
        let snapshot = tree.finish();
        assert_eq!(snapshot.nodes.len(), 3);
        assert!(snapshot.nodes[1].protected);
        assert_eq!(snapshot.nodes[1].name, None);
        assert_eq!(snapshot.nodes[2].name.as_deref(), Some("submit"));
        let wire = serde_json::to_string(&snapshot).unwrap();
        for forbidden in [
            "protected name",
            "editable value",
            "descendant",
            "\"value\"",
        ] {
            assert!(!wire.contains(forbidden));
        }
    }

    #[test]
    fn app_filter_is_lazy_exact_and_fails_closed() {
        assert!(!app_excluded::<String>(&[], || panic!("unnecessary probe")));
        let excluded = [" Com.Example.Editor ".into()];
        for app in [None, Some("  "), Some("com.example.EDITOR")] {
            assert!(app_excluded(&excluded, || app));
            assert!(matches!(
                SnapshotBuilder::new(BINDING, 8, window(app), &excluded, LIMITS, Instant::now()),
                Err(DesktopError::Unavailable(_))
            ));
        }
        assert!(!app_excluded(&excluded, || Some("com.example.editor.pro")));
    }

    #[derive(Default)]
    struct Provider {
        sample: Option<SemanticSnapshot>,
        calls: AtomicUsize,
    }

    impl SemanticProvider for Provider {
        fn snapshot<'a>(
            &'a self,
            _: SurfaceBindingRef,
            _: u64,
            _: &'a [String],
            _: SnapshotLimits,
        ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                match &self.sample {
                    Some(snapshot) => Ok(snapshot.clone()),
                    None => std::future::pending().await,
                }
            })
        }

        fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
            Box::pin(async {
                Ok(EntryEvidence {
                    window: Some(window(Some("editor"))),
                    sample: EntryEvidenceRef {
                        sampled_mono_us: 7,
                        source: EntrySource::AtSpi,
                        state: EntryState::Protected,
                        reason: None,
                    },
                })
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn helper_boundary_rechecks_marked_nodes_and_descendants() {
        let mut sample = builder(LIMITS).finish();
        let mut protected = node(1, None, "secret");
        protected.protected = true;
        sample.nodes = vec![protected, node(2, Some(1), "child")];
        let bytes = rmp_serde::to_vec(&sample).unwrap();
        let coordinator = SemanticCoordinator::new(Arc::new(Provider {
            sample: Some(rmp_serde::from_slice(&bytes).unwrap()),
            ..Default::default()
        }));
        let sample = coordinator.snapshot(BINDING, 8, &[], LIMITS).await.unwrap();
        assert_eq!(sample.nodes.len(), 1);
        assert!(sample.nodes[0].protected);
        assert!(sample.nodes[0].name.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn traversal_cannot_block_entry_or_queue_restarts() {
        let provider = Arc::new(Provider::default());
        let coordinator = SemanticCoordinator::new(provider.clone());
        let mut stalled = coordinator.snapshot(BINDING, 8, &[], LIMITS);
        assert!(futures::poll!(&mut stalled).is_pending());
        assert!(coordinator.snapshot(BINDING, 8, &[], LIMITS).await.is_err());
        assert_eq!(
            coordinator.focused_entry().await.unwrap().sample.state,
            EntryState::Protected
        );
        assert!(matches!(stalled.await, Err(DesktopError::Unavailable(_))));
        assert!(coordinator.snapshot(BINDING, 8, &[], LIMITS).await.is_err());
        assert_eq!(provider.calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            coordinator.focused_entry().await.unwrap().sample.state,
            EntryState::Protected
        );
        tokio::time::advance(STATELESS_TIMEOUT).await;
        assert!(coordinator.snapshot(BINDING, 8, &[], LIMITS).await.is_err());
        assert_eq!(provider.calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn semantic_only_preserves_sampling_and_refuses_unusable_results() {
        let mut tree = builder(LIMITS);
        tree.push(node(1, None, "first"), EntryState::Clear);
        tree.push(node(2, None, "second"), EntryState::Clear);
        let provider = Arc::new(Provider {
            sample: Some(tree.finish()),
            ..Provider::default()
        });
        let coordinator = SemanticCoordinator::new(provider.clone());
        let native = SurfaceBinding {
            reference: BINDING,
            kind: SurfaceKind::Native,
        };
        let external = SurfaceBinding {
            kind: SurfaceKind::ExternalCapture,
            ..native
        };
        assert!(
            coordinator
                .semantic_only(true, native, 8, &[], LIMITS)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            coordinator
                .semantic_only(false, external, 8, &[], LIMITS)
                .await
                .is_err()
        );
        assert_eq!(provider.calls.load(Ordering::Relaxed), 0);
        let sample = coordinator
            .semantic_only(false, native, 8, &[], SnapshotLimits { nodes: 1, ..LIMITS })
            .await
            .unwrap()
            .unwrap();
        assert!(sample.truncated);
        assert_eq!(sample.nodes.len(), 1);
        assert_eq!(sample.binding, BINDING);
        assert_eq!(sample.topology_revision, 8);
        assert_eq!(sample.sampled_mono_us, 5000);
        let wire = serde_json::to_string(&sample).unwrap();
        assert!(
            !wire.contains("image") && !wire.contains("observation_id") && !wire.contains("pixels")
        );
        assert!(
            coordinator
                .semantic_only(false, native, 8, &["Editor".into()], LIMITS)
                .await
                .is_err()
        );
        let changed = SurfaceBindingRef {
            binding_generation: 4,
            ..BINDING
        };
        assert!(coordinator.snapshot(changed, 8, &[], LIMITS).await.is_err());
    }

    #[test]
    fn restart_delay_grows_caps_and_resets_after_success() {
        let mut health = RestartBackoff::default();
        let mut now = Instant::now();
        for ms in [250, 500, 1000, 2000, 4000, 4000] {
            assert!(health.ready(now));
            health.failed(now);
            now += Duration::from_millis(ms);
            assert!(!health.ready(now - Duration::from_millis(1)));
        }
        health.healthy();
        health.failed(now);
        assert!(health.ready(now + STATELESS_TIMEOUT));
    }
}
