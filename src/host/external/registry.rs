use std::{collections::HashMap, time::Duration};

use super::{requests::Requests, *};
use crate::control::{HeldInputState, HeldInputs, HoldState};

/// Only Reserved is a new correlated operation. Owner still performs admission.
pub enum ExternalRoute {
    Reply(ExternalReply),
    Reserved {
        client: ClientId,
        request_id: RequestId,
        applicable_turn: Option<u64>,
        mutation: CanonicalMutation,
    },
    SemanticOnly(ClientId),
    Forward(ExternalRequest),
}

fn result(state: RequestState) -> ExternalRoute {
    ExternalRoute::Reply(ExternalReply::Result(state))
}

struct Registration {
    last_activity: Instant,
    watermark: Option<RequestId>,
}

/// One per daemon instance and Session. Request connection lifetimes never
/// enter this table. Replace it on Session reset, including the result history.
pub struct ExternalRegistry {
    session_id: String,
    capabilities: HostCapabilities,
    clients: HashMap<ClientId, Registration>,
    turn: Option<ExternalTurn>,
    command: Option<(CommandDestination, String)>,
    requests: Requests,
}

impl ExternalRegistry {
    pub fn new(session_id: String, capabilities: HostCapabilities) -> Self {
        Self {
            session_id,
            capabilities: capabilities.for_client(capabilities.client_scope),
            clients: HashMap::new(),
            turn: None,
            command: None,
            requests: Requests::default(),
        }
    }

    pub(crate) fn set_capabilities(&mut self, capabilities: HostCapabilities) {
        self.capabilities = capabilities.for_client(capabilities.client_scope);
    }

    pub(crate) fn max_hold_ms(&self) -> u16 {
        self.capabilities.surface.max_hold_ms
    }

    pub(crate) fn next_expiry(&self, timeout: Duration) -> Option<Instant> {
        self.clients
            .values()
            .map(|c| c.last_activity)
            .min()
            .map(|at| at + timeout)
    }

    pub fn register_client(&mut self, now: Instant) -> HostCapabilities {
        let client = ClientId(uuid::Uuid::new_v4());
        self.clients.insert(
            client,
            Registration {
                last_activity: now,
                watermark: None,
            },
        );
        HostCapabilities {
            client_scope: client,
            ..self.capabilities.clone()
        }
    }

    pub fn retire_client(&mut self, client: ClientId) {
        self.clients.remove(&client);
        self.requests.remove_client(client);
        if matches!(&self.command, Some((CommandDestination::External(id), _)) if *id == client) {
            self.command = None;
        }
        if let Some(turn) = &mut self.turn
            && turn.client == client
            && turn.active()
        {
            turn.state = ExternalTurnState::Cancelled;
        }
    }

    /// Only discard coordination. Session pause and release belong to Owner.
    pub fn expire_inactive(&mut self, now: Instant, timeout: Duration) -> Vec<ClientId> {
        let expired: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| now.duration_since(c.last_activity) >= timeout)
            .map(|(&id, _)| id)
            .collect();
        for &client in &expired {
            self.retire_client(client);
        }
        expired
    }

    pub(crate) fn replan(&mut self, origin: ProposalOrigin) {
        if let Some(turn) = self
            .turn
            .as_mut()
            .filter(|t| t.active() && t.id == origin.turn_id)
        {
            turn.origin = origin;
            turn.state = ExternalTurnState::Working;
        }
    }

    pub fn turn(&self) -> Option<&ExternalTurn> {
        self.turn.as_ref()
    }

    fn touch(&mut self, client: ClientId, now: Instant) -> Result<(), HostError> {
        let registration = self
            .clients
            .get_mut(&client)
            .ok_or_else(|| HostError::Unavailable("client registration expired".into()))?;
        registration.last_activity = now;
        if let Some(turn) = &mut self.turn
            && turn.client == client
            && turn.active()
        {
            turn.last_activity = now;
        }
        Ok(())
    }

    pub(crate) fn authorize_read(
        &mut self,
        client: ClientId,
        now: Instant,
    ) -> Result<(), HostError> {
        if !self.capabilities.operations.observe {
            return Err(HostError::Unavailable("observation unavailable".into()));
        }
        self.touch(client, now)
    }

    /// One outstanding handoff. Never overwrite or reroute an unread command.
    pub fn handoff(
        &mut self,
        destination: CommandDestination,
        text: String,
    ) -> Result<(), HostError> {
        if self.command.is_some() {
            return Err(HostError::Unavailable("command pending".into()));
        }
        if let CommandDestination::External(client) = destination
            && (!self.capabilities.operations.take_command || !self.clients.contains_key(&client))
        {
            return Err(HostError::Unavailable(
                "command destination unavailable".into(),
            ));
        }
        self.command = Some((destination, text));
        Ok(())
    }

    fn take(&mut self, destination: CommandDestination) -> Option<String> {
        self.command
            .take_if(|(target, _)| *target == destination)
            .map(|(_, text)| text)
    }

    pub fn take_local_command(&mut self) -> Option<String> {
        self.take(CommandDestination::LocalBrain)
    }

    /// Resolve an omitted envelope observation before constructing ActRequest
    /// or AnnotationRequest. A retry uses the original reference, even if the
    /// client's latest observation has since changed.
    pub fn resolve_observation(
        &self,
        client: ClientId,
        id: RequestId,
        explicit: Option<ObservationRef>,
        latest: impl FnOnce() -> Option<ObservationRef>,
    ) -> Result<ObservationRef, RefusalCode> {
        let registration = self
            .clients
            .get(&client)
            .ok_or(RefusalCode::ResultUnavailable)?;
        if let Some(observation) = explicit {
            return Ok(observation);
        }
        if let Some(record) = self.requests.find(client, id) {
            return match &record.canonical {
                CanonicalMutation::Act(a) => Ok(a.observation),
                CanonicalMutation::Annotate(a) => Ok(a.observation),
                _ => Err(RefusalCode::IdempotencyConflict),
            };
        }
        if registration.watermark.is_some_and(|last| id.0 <= last.0) {
            return Err(RefusalCode::ResultUnavailable);
        }
        latest().ok_or(RefusalCode::StaleContext)
    }

    pub fn get_result(&self, client: ClientId, id: RequestId) -> RequestState {
        self.requests
            .find(client, id)
            .map(|record| record.state.clone())
            .unwrap_or(RequestState::Refused(RefusalCode::ResultUnavailable))
    }

    pub fn settle(&mut self, client: ClientId, id: RequestId, state: RequestState) {
        if state == RequestState::Refused(RefusalCode::ProtectedEntry) {
            self.forget_protected(client, id);
        } else {
            self.requests.settle(client, id, state);
        }
    }

    /// May also be called before reservation if protection is already known.
    pub fn forget_protected(&mut self, client: ClientId, id: RequestId) {
        if let Some(reg) = self.clients.get_mut(&client)
            && reg.watermark.is_none_or(|last| last.0 < id.0)
        {
            reg.watermark = Some(id);
        }
        self.requests.forget(client, id);
    }

    /// Called by the serialized Owner before starting any capture, traversal,
    /// command consumption or effect. GetResult never reserves or advances IDs.
    pub fn prepare(
        &mut self,
        request: ExternalRequest,
        now: Instant,
    ) -> Result<ExternalRoute, HostError> {
        use CanonicalMutation as M;
        use ExternalRequest as R;
        let ops = self.capabilities.operations;
        request.validate_selectors()?;
        let unavailable = || HostError::Unavailable("external operation unavailable".into());
        let (client, id, mutation, enabled) = match request {
            R::RegisterClient => {
                return Ok(ExternalRoute::Reply(ExternalReply::Registered(
                    self.register_client(now),
                )));
            }
            R::RetireClient { client } => {
                self.retire_client(client);
                return Ok(ExternalRoute::Reply(ExternalReply::Acknowledged));
            }
            R::GetResult { client, request_id } => {
                if !ops.get_result {
                    return Err(unavailable());
                }
                if self.clients.contains_key(&client) {
                    self.touch(client, now)?;
                }
                return Ok(result(self.get_result(client, request_id)));
            }
            R::Observe {
                client,
                include_image,
                ..
            } => {
                if !include_image && !ops.semantic_only {
                    return Err(unavailable());
                }
                self.authorize_read(client, now)?;
                return Ok(if include_image {
                    ExternalRoute::Forward(request)
                } else {
                    ExternalRoute::SemanticOnly(client)
                });
            }
            R::Crop { client, .. } if ops.crop => return self.forward(client, request, now),
            R::Wait { client, .. } if ops.wait => return self.forward(client, request, now),
            R::Verify { client, .. } if ops.verify => return self.forward(client, request, now),
            R::Companion { client, .. } if ops.companion => {
                return self.forward(client, request, now);
            }
            R::ReadSessionEvents { client, .. } if ops.read_session_events => {
                return self.forward(client, request, now);
            }
            R::BeginTurn { client, request_id } => {
                (client, request_id, M::BeginTurn, ops.external_turn)
            }
            R::TakeCommand { client, request_id } => {
                (client, request_id, M::TakeCommand, ops.take_command)
            }
            R::Act {
                client,
                request_id,
                action,
            } => (client, request_id, M::Act(action), ops.act),
            R::Annotate {
                client,
                request_id,
                annotation,
            } => (client, request_id, M::Annotate(annotation), ops.annotate),
            R::Release {
                client,
                request_id,
                step,
            } => (client, request_id, M::Release(step), ops.release),
            R::Finish {
                client,
                request_id,
                turn_id,
            } => (client, request_id, M::Finish { turn_id }, ops.external_turn),
            _ => return Err(unavailable()),
        };
        if !enabled {
            return Err(unavailable());
        }
        self.reserve(client, id, mutation, now)
    }

    fn reserve(
        &mut self,
        client: ClientId,
        id: RequestId,
        mutation: CanonicalMutation,
        now: Instant,
    ) -> Result<ExternalRoute, HostError> {
        use CanonicalMutation as M;
        self.touch(client, now)?;
        let mutation = mutation.normalized()?;
        let active = self.turn.as_ref().filter(|turn| turn.active());
        let turn = match &mutation {
            M::BeginTurn | M::TakeCommand => None,
            M::Finish { turn_id } => Some(*turn_id),
            M::Release(step) => Some(step.origin.turn_id),
            M::Act(_) | M::Annotate(_) => active.filter(|t| t.client == client).map(|t| t.id),
        };
        let watermark = &mut self.clients.get_mut(&client).unwrap().watermark;
        if let Some(state) = self
            .requests
            .reserve(client, watermark, turn, id, &mutation)?
        {
            return Ok(result(state));
        }
        let state = match &mutation {
            M::TakeCommand => {
                RequestState::Command(self.take(CommandDestination::External(client)))
            }
            M::BeginTurn if active.is_some() => {
                RequestState::Refused(RefusalCode::InputUnavailable)
            }
            M::Release(step)
                if step.origin.session_id != self.session_id
                    || !active
                        .is_some_and(|t| t.client == client && t.id == step.origin.turn_id) =>
            {
                RequestState::Refused(RefusalCode::StaleContext)
            }
            M::Act(_) | M::Annotate(_) if active.is_some_and(|t| t.client != client) => {
                RequestState::Refused(RefusalCode::StaleContext)
            }
            _ => {
                return Ok(ExternalRoute::Reserved {
                    client,
                    request_id: id,
                    applicable_turn: turn,
                    mutation,
                });
            }
        };
        self.settle(client, id, state.clone());
        Ok(result(state))
    }

    fn forward(
        &mut self,
        client: ClientId,
        request: ExternalRequest,
        now: Instant,
    ) -> Result<ExternalRoute, HostError> {
        self.touch(client, now)?;
        Ok(ExternalRoute::Forward(request))
    }

    /// Allocate only after BeginTurn has been reserved, never for a replay.
    pub fn begin_turn(
        &mut self,
        client: ClientId,
        id: RequestId,
        now: Instant,
        allocate: impl FnOnce() -> Result<ProposalOrigin, RefusalCode>,
    ) -> RequestState {
        let Some(record) = self.requests.find(client, id) else {
            return RequestState::Refused(RefusalCode::ResultUnavailable);
        };
        if record.canonical != CanonicalMutation::BeginTurn {
            return RequestState::Refused(RefusalCode::IdempotencyConflict);
        }
        if record.state != RequestState::Pending {
            return record.state.clone();
        }
        let state = if self.turn.as_ref().is_some_and(ExternalTurn::active) {
            RequestState::Refused(RefusalCode::InputUnavailable)
        } else {
            match allocate() {
                Ok(origin) if origin.session_id == self.session_id => {
                    self.turn = Some(ExternalTurn {
                        id: origin.turn_id,
                        client,
                        origin: origin.clone(),
                        state: ExternalTurnState::Working,
                        last_activity: now,
                    });
                    RequestState::Begun(origin)
                }
                Ok(_) => RequestState::Refused(RefusalCode::StaleContext),
                Err(code) => RequestState::Refused(code),
            }
        };
        self.settle(client, id, state.clone());
        state
    }

    /// Owner reports the phase of admitted work. Match the prior phase including
    /// the ReviewId so late decisions cannot advance a different review.
    pub fn transition(
        &mut self,
        client: ClientId,
        turn_id: u64,
        from: ExternalTurnState,
        to: ExternalTurnState,
        now: Instant,
    ) -> Result<(), RefusalCode> {
        use ExternalTurnState::*;
        let turn = self
            .turn
            .as_mut()
            .filter(|t| t.client == client && t.id == turn_id && t.state == from && t.active())
            .ok_or(RefusalCode::StaleContext)?;
        if !matches!(
            (from, to),
            (Working, Executing | Reviewing(_))
                | (Executing, Working | Reviewing(_))
                | (Reviewing(_), Working | Executing)
                | (_, Cancelled)
        ) {
            return Err(RefusalCode::StaleContext);
        }
        turn.state = to;
        turn.last_activity = now;
        self.clients.get_mut(&client).unwrap().last_activity = now;
        Ok(())
    }

    pub fn finish(
        &mut self,
        client: ClientId,
        id: RequestId,
        hold: HoldState,
        held: &HeldInputs,
        now: Instant,
    ) -> RequestState {
        let Some(record) = self.requests.find(client, id) else {
            return RequestState::Refused(RefusalCode::ResultUnavailable);
        };
        let CanonicalMutation::Finish { turn_id } = record.canonical else {
            return RequestState::Refused(RefusalCode::IdempotencyConflict);
        };
        if record.state != RequestState::Pending {
            return record.state.clone();
        }
        let state = match &mut self.turn {
            Some(turn) if turn.client == client && turn.id == turn_id && turn.active() => {
                if turn.state != ExternalTurnState::Working
                    || !matches!(hold, HoldState::Free | HoldState::Released)
                    || held.state != HeldInputState::Known
                    || !held.keys.is_empty()
                    || !held.buttons.is_empty()
                    || !held.modifiers.is_empty()
                    || !held.unresolved.is_empty()
                {
                    RequestState::Refused(RefusalCode::InputUnavailable)
                } else {
                    turn.state = ExternalTurnState::Finished;
                    turn.last_activity = now;
                    RequestState::Completed
                }
            }
            _ => RequestState::Refused(RefusalCode::StaleContext),
        };
        self.settle(client, id, state.clone());
        state
    }
}

impl ExternalTurn {
    pub fn active(&self) -> bool {
        !matches!(
            self.state,
            ExternalTurnState::Finished | ExternalTurnState::Cancelled
        )
    }
}
