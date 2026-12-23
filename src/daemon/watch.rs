//! Passive condition notifications. Each resident worker owns its comparison baseline.

use std::{sync::Arc, time::Duration};

use crate::{
    config::{AppConfig, WatchConfig},
    control::{ControlConfig, ExecutionMode},
    desktop::{CaptureRequest, DesktopBackend, Observation},
    frame::FrameGate,
    models::{
        ConditionInput, ConditionVerdict, Ctx, Decider, DecisionPlan, DisclosureTier,
        ResolvedRoute, SessionMeter, Tariff,
    },
    overlay::Overlay,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::watch,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchState {
    #[default]
    Idle,
    Watching,
    Matched,
    LocalOnly,
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchStatus {
    pub state: WatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_match_ms: Option<u64>,
    #[serde(default)]
    pub calls_used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub struct Watcher {
    config: WatchConfig,
    coverage: bool,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    request: CaptureRequest,
    decider: Arc<dyn Decider>,
    route: Option<ResolvedRoute>,
    meter: SessionMeter,
    timeout: Duration,
    status: watch::Sender<WatchStatus>,
}

fn is_free_local(route: &ResolvedRoute) -> bool {
    route.disclosure == DisclosureTier::Local
        && route.engine.is_known_local_engine()
        && route.tariff == Some(Tariff::FreeLocal)
}

impl Watcher {
    /// Use the plan and meter that were bound to this exact decider. A local
    /// first composite can still upload a frame to its secondary route.
    pub fn new(
        app: &AppConfig,
        plan: DecisionPlan,
        meter: SessionMeter,
        decider: Arc<dyn Decider>,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
    ) -> Self {
        let config = app.watch.clone();
        let mut status = WatchStatus::default();
        if config.enabled && config.condition.is_some() {
            status.condition.clone_from(&config.condition);
            status.state = WatchState::Watching;
            match &plan {
                DecisionPlan::Disabled => status.unavailable("Decider disabled"),
                DecisionPlan::Local => {}
                DecisionPlan::Composite { remote, .. } => {
                    let free_local = is_free_local(remote);
                    if !free_local && !config.allow_remote {
                        status.state = WatchState::LocalOnly;
                    } else if !free_local && config.max_calls.is_none() {
                        status.unavailable("Remote watching requires a call limit");
                    } else if !remote.capabilities.decision_vision {
                        status.unavailable("Decider lacks visual condition support");
                    }
                }
            }
        }
        let control = ControlConfig::from(app);
        let mut request = control.capture;
        let mut timeout = control.model_timeout;
        let route = match plan {
            DecisionPlan::Composite { remote, .. } => {
                request.max_size = remote.vision_max_edge.map(|edge| (edge, edge));
                timeout = Duration::from_secs(remote.timeout_secs);
                Some(remote)
            }
            _ => None,
        };
        Self {
            config,
            coverage: desktop
                .configure_exclusions(&app.privacy.excluded_apps)
                .is_ok(),
            desktop,
            overlay,
            request,
            decider,
            route,
            meter,
            timeout,
            status: watch::channel(status).0,
        }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<WatchStatus> {
        self.status.subscribe()
    }

    pub(super) fn status(&self) -> WatchStatus {
        self.status.borrow().clone()
    }

    /// Take one private sample without advancing the foreground frame sequence.
    pub async fn capture(&self, cancel: &CancellationToken) -> Option<Observation> {
        if !self.coverage || cancel.is_cancelled() {
            return None;
        }
        let sample = async {
            self.overlay.hide_for_capture().await.ok()?;
            if cancel.is_cancelled() {
                return None;
            }
            let frame = self
                .desktop
                .observe_passive(self.request.clone())
                .await
                .ok()?;
            // The trait default delegates to observe(). Never accept that ID.
            (frame.observation_id == 0).then_some(frame)
        };
        // Poll hide before cancellation so every restore has a matching request.
        // A timeout or Stop can interrupt the read, never its restoration.
        let frame = tokio::select! {
            biased;
            frame = timeout(self.timeout, sample) => frame.ok().flatten(),
            _ = cancel.cancelled() => None,
        };
        self.overlay.restore_after_capture().await.ok()?;
        frame.filter(|_| !cancel.is_cancelled())
    }

    pub(super) async fn run(&self, cancel: CancellationToken) {
        let mut status = self.status();
        if status.state != WatchState::Watching {
            return;
        }
        let Some(condition) = &self.config.condition else {
            return;
        };
        let mut gate = FrameGate::default();
        let interval = Duration::from_millis(self.config.interval_ms);
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut delay = Duration::ZERO;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(delay) => {},
            }
            // Sleep between samples. Slow capture or inference never creates a backlog.
            delay = interval;
            if self.overlay.active_trusted().is_some() {
                continue;
            }
            let Some(frame) = self.capture(&cancel).await else {
                let mut unavailable = status.clone();
                unavailable.unavailable("Passive capture unavailable");
                self.publish(&unavailable);
                continue;
            };
            // Keep the full-raster signature scan off the input-monitor runtime.
            let scan = tokio::task::spawn_blocking(move || {
                let changed = gate.observe(&frame).dirty_rect.is_some();
                (gate, frame, changed)
            });
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                result = scan => result,
            };
            let Ok((baseline, frame, changed)) = result else {
                status.unavailable("Frame comparison unavailable");
                self.publish(&status);
                return;
            };
            gate = baseline;
            if !changed {
                self.publish(&status);
                continue;
            }
            if let Some(route) = &self.route
                && let Err(err) = self.meter.reserve(route)
            {
                status.unavailable(&err.to_string());
                self.status.send_replace(status);
                return;
            }
            // Do not charge or retry an unchanged scene, even on uncertainty.
            gate.mark_sent(frame.observation_id);
            status.calls_used += 1;
            status.state = WatchState::Watching;
            status.note = None;
            self.publish(&status);
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                result = self.assess(&cancel, &session_id, condition, frame) => result,
            };
            match result {
                Ok(ConditionVerdict::Match { .. }) => {
                    status.state = WatchState::Matched;
                    status.last_match_ms = Some(
                        std::time::UNIX_EPOCH
                            .elapsed()
                            .unwrap_or_default()
                            .as_millis() as u64,
                    );
                }
                Ok(ConditionVerdict::NoMatch { .. }) => {}
                Ok(ConditionVerdict::Uncertain { reason }) => status.unavailable(&reason),
                Err(reason) => status.unavailable(reason),
            }
            if self
                .config
                .max_calls
                .is_some_and(|limit| status.calls_used >= limit)
            {
                if status.state == WatchState::Watching {
                    status.unavailable("Watch call limit reached");
                }
                self.status.send_replace(status);
                return;
            }
            self.publish(&status);
        }
        self.status.send_replace(WatchStatus::default());
    }

    fn publish(&self, status: &WatchStatus) {
        if *self.status.borrow() != *status {
            self.status.send_replace(status.clone());
        }
    }

    async fn assess(
        &self,
        cancel: &CancellationToken,
        session_id: &str,
        condition: &str,
        frame: Observation,
    ) -> Result<ConditionVerdict, &'static str> {
        let token = cancel.child_token();
        let _guard = token.clone().drop_guard();
        let deadline = Instant::now() + self.timeout;
        let free_local = self.route.as_ref().is_some_and(is_free_local);
        let ctx = Ctx {
            budget: (!free_local).then(|| self.meter.budget_guard()),
            memory: Default::default(),
            execution_mode: ExecutionMode::Guide,
            command_origin: None,
            session_id: session_id.to_owned(),
            generation_id: 0,
            deadline,
            cancellation_token: token,
        };
        let input = ConditionInput {
            frame: frame.frame,
            condition: condition.to_owned(),
        };
        timeout_at(deadline, self.decider.assess_condition(ctx, input))
            .await
            .map_err(|_| "Condition assessment timed out")?
            .map_err(|_| "Condition assessment failed")
    }
}

impl WatchStatus {
    fn unavailable(&mut self, reason: &str) {
        self.state = WatchState::Unavailable;
        self.note = Some(
            reason
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect(),
        );
    }
}
