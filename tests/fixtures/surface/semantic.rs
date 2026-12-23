//! Independent semantic and input lanes for the offline native cases.
use crate::support::Harness;
use deskdive::{
    control::EntryEvidenceRef,
    desktop::{
        Capabilities, CaptureRequest, CheckResult, DesktopBackend, DesktopError, EntryEvidence,
        EntrySource, EntryState, InputEvent, Observation, Primitive, Receipt, Rect, TargetBinding,
        TextEntryEvidence, WindowIdentity,
        semantic::{
            SemanticCoordinator, SemanticNode, SemanticProvider, SemanticSnapshot, SnapshotLimits,
        },
    },
    surface::SurfaceBindingRef,
};
use futures::{future::BoxFuture, stream::BoxStream};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub struct Provider {
    pub snapshot_worker: Option<deskdive::subprocess::HelperConfig>,
    /// 0 = permanent hang, 1 = crash, 2 = snapshot with hostile protected subtree.
    pub snapshot_mode: AtomicU8,
    pub snapshots: AtomicUsize,
    /// 0 = protected, 1 = timeout, 2 = clear.
    pub entry_mode: AtomicU8,
    pub entered: Notify,
}

impl SemanticProvider for Provider {
    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        _: &'a [String],
        _: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        Box::pin(async move {
            self.snapshots.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            if let Some(config) = &self.snapshot_worker {
                use deskdive::subprocess::{OsSupervisor, Supervisor};
                let helper = OsSupervisor
                    .spawn(config.clone(), Default::default())
                    .await
                    .unwrap();
                helper.send(b"snapshot".to_vec()).await.unwrap();
                let error = helper
                    .receive()
                    .await
                    .expect_err("worker exited without a reply");
                return Err(DesktopError::Backend(format!("{error:?}")));
            }
            match self.snapshot_mode.load(Ordering::SeqCst) {
                0 => std::future::pending().await,
                1 => Err(DesktopError::Backend("fixture worker crashed".into())),
                _ => Ok(SemanticSnapshot {
                    binding,
                    topology_revision,
                    sampled_mono_us: 1,
                    window: identity(),
                    nodes: vec![
                        SemanticNode {
                            id: 1,
                            parent: None,
                            role: "password".into(),
                            protected: true,
                            name: Some("fixture private name".into()),
                            bounds: None,
                        },
                        SemanticNode {
                            id: 2,
                            parent: Some(1),
                            role: "text".into(),
                            protected: false,
                            name: Some("fixture private descendant".into()),
                            bounds: None,
                        },
                        SemanticNode {
                            id: 7,
                            parent: None,
                            role: "button".into(),
                            protected: false,
                            name: Some("Format".into()),
                            bounds: Some(Rect {
                                x: 10,
                                y: 20,
                                width: 30,
                                height: 20,
                            }),
                        },
                    ],
                    truncated: false,
                }),
            }
        })
    }

    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        Box::pin(async move {
            let state = match self.entry_mode.load(Ordering::SeqCst) {
                0 => EntryState::Protected,
                1 => return std::future::pending().await,
                _ => EntryState::Clear,
            };
            Ok(EntryEvidence {
                window: Some(identity()),
                sample: EntryEvidenceRef {
                    sampled_mono_us: 1,
                    source: EntrySource::AtSpi,
                    state,
                    reason: None,
                },
            })
        })
    }
}

fn identity() -> WindowIdentity {
    WindowIdentity {
        id: "0".into(),
        app: Some("Editor".into()),
        process_id: None,
        lifetime: None,
    }
}

pub struct Native {
    pub io: Arc<Harness>,
    pub semantics: Arc<SemanticCoordinator>,
    pub exclusion: AtomicBool,
}

impl DesktopBackend for Native {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.io.observe(request)
    }
    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            let mut obs = self.io.observe(request).await?;
            obs.observation_id = 0;
            Ok(obs)
        })
    }
    fn preflight<'a>(&'a self, pin: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        self.io.preflight(pin)
    }
    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.io.apply(id, primitive, cancel)
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.io.events()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            capture_exclusion: self.exclusion.load(Ordering::SeqCst),
            ..self.io.capabilities()
        }
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.io.release_all_inputs()
    }
    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        Box::pin(async move {
            Ok(
                match self.semantics.focused_entry().await.map(|e| e.sample.state) {
                    Ok(EntryState::Protected) => TextEntryEvidence::Protected,
                    Ok(EntryState::Clear) => TextEntryEvidence::Clear,
                    _ => TextEntryEvidence::Unavailable,
                },
            )
        })
    }
    fn check_app_exclusion(&self, _: Rect, _: &[String]) -> CheckResult {
        if self.exclusion.load(Ordering::SeqCst) {
            CheckResult::Matched
        } else {
            CheckResult::Unavailable
        }
    }
}
