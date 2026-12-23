use super::*;

impl Owner {
    pub(in crate::control::owner) fn has_work(&self) -> bool {
        self.dialogue.is_some()
            || self.job.is_some()
            || self.playback.is_some()
            || self.speech.is_some()
    }

    fn deferred_withdrawn(&mut self) {
        if !self.command_acted {
            self.record_outcome(CommandOutcome::Cancelled);
        }
    }

    fn check_memory_reload(&self) -> Result<(), ControlError> {
        if self.dialogue.is_some() {
            self.models.brain.check_memory_reload()?;
        }
        Ok(())
    }

    pub(in crate::control::owner) fn apply_memory_snapshot(
        &mut self,
        snapshot: crate::config::MemorySnapshot,
    ) -> Result<(), ControlError> {
        self.check_memory_reload()?;
        self.install_memory_snapshot(snapshot)
    }

    fn install_memory_snapshot(
        &mut self,
        snapshot: crate::config::MemorySnapshot,
    ) -> Result<(), ControlError> {
        self.context
            .reload_memory(Some(snapshot.clone()))
            .map_err(|reason| ControlError::InvalidRequest(reason.into()))?;
        if let Some(brain) = &mut self.dialogue {
            self.context.begin_flush();
            let summary = self.context.conversation.summary();
            self.replacement_summary = Some(summary.clone());
            brain.memory_reload = Some(Arc::new(crate::config::EpochSnapshot {
                execution_mode: self.config.execution_mode,
                anchors: Default::default(),
                summary,
                memory: Some(snapshot),
            }));
            brain.flush_memory();
        }
        Ok(())
    }

    pub(in crate::control::owner) async fn command(
        &mut self,
        origin: CommandOrigin,
        text: String,
        reply: Option<CommandReply>,
    ) {
        let instant = if origin == CommandOrigin::CommittedSpeech
            && let Some(literal) = dictation(&text)
        {
            Some(Update::Ready(Action::Text(literal.into())))
        } else {
            self.desktop
                .capabilities()
                .capture
                .then(|| instant::parse(&text))
                .flatten()
        };
        self.admit_command(origin, text, reply, instant).await;
    }

    pub(in crate::control::owner) fn reject_command(
        &self,
        reply: Option<CommandReply>,
        error: ControlError,
    ) {
        if let Some(reply) = reply {
            reply.reject(error);
        } else {
            self.report_error(error);
        }
    }

    pub(in crate::control::owner) async fn admit_command(
        &mut self,
        origin: CommandOrigin,
        text: String,
        reply: Option<CommandReply>,
        instant: Option<Update>,
    ) {
        let external_voice_grant = origin == CommandOrigin::CommittedSpeech
            && reply.is_some()
            && self.voice_grant.is_none()
            && self.authority.current_owner() == Some(GrantOwner::Voice);
        let error = if blocked(self.status.state) || !self.authority.is_active() {
            Some(ControlError::Blocked(self.status.state))
        } else if origin == CommandOrigin::CommittedSpeech
            && self.voice_grant.is_none()
            && !external_voice_grant
            && let Some(holder) = self.authority.current_owner()
        {
            Some(ControlError::Busy(holder))
        } else if !origin.can_remember() && gate::local_command(&text) {
            Some(ControlError::InvalidRequest(
                "Local command requires trusted input".into(),
            ))
        } else if text.trim().is_empty() {
            Some(ControlError::InvalidRequest("Empty command".into()))
        } else {
            instant
                .as_ref()
                .and_then(|update| self.input_error(update, true))
        };
        if let Some(error) = error {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        if let Some(intent) = RememberIntent::parse(&text) {
            // A refused reload must leave the note safe to retry.
            if let Err(error) = self.check_memory_reload() {
                self.reject_command(reply, error);
                return;
            }
            let temporary = origin == CommandOrigin::CommittedSpeech
                && self.voice_grant.is_none()
                && !external_voice_grant;
            if temporary && let Err(error) = self.acquire_voice_grant() {
                if let Some(reply) = reply {
                    reply.reject(error);
                }
                return;
            }
            let result = intent.persist(origin, &self.config.memory).await;
            if temporary {
                self.release_voice_grant();
            }
            match result {
                Ok(snapshot) => {
                    if let Err(error) = self.install_memory_snapshot(snapshot) {
                        self.reject_command(reply, error);
                        return;
                    }
                    self.overlay
                        .set_companion_outcome(CommandOutcome::Completed);
                    match reply {
                        Some(CommandReply::Accepted(tx)) => {
                            let _ = tx.send(Ok(()));
                        }
                        Some(CommandReply::Terminal(tx)) => {
                            let _ = tx.send(Ok(CommandReport::default()));
                        }
                        None => {}
                    }
                }
                Err(error) => self.reject_command(reply, error),
            }
            return;
        }
        if instant.is_none() && brain::is_disabled(&self.models.brain) {
            let caps = self.desktop.capabilities();
            if caps.capture
                && caps.input_injection
                && self.browser_check.is_none()
                && browser_candidate(&text)
            {
                // A shortcut needs live focus. Keep the check cancellable and
                // leave the client's observation and current Turn untouched.
                let work = self.work();
                let request = self.config.capture.clone();
                self.browser_check = Some(Box::pin(async move {
                    let shortcut = work
                        .wait(work.desktop.observe_passive(request))
                        .await
                        .and_then(|frame| {
                            instant::parse_browser(&text, frame.active_window.as_ref())
                                .ok_or_else(|| brain::no_brain_selected().into())
                        });
                    (origin, text, reply, shortcut)
                }));
            } else {
                self.reject_command(reply, brain::no_brain_selected().into());
            }
            return;
        }
        let mut mic = self.speech.take();
        if let Some(microphone) = &mut mic {
            microphone.onset = SpeechOnset::default();
            microphone.check = None;
        }
        if matches!(self.status.state, Ready | Listening)
            && self.job.is_none()
            && self.dialogue.as_ref().is_some_and(|brain| brain.dormant)
        {
            self.partial(String::new());
            self.repeats.reset();
            self.progress = gate::ProgressGuard::default();
            self.status.state = Running;
        } else if let Err(error) = self.interrupt(Running).await {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        if origin == CommandOrigin::CommittedSpeech
            && !external_voice_grant
            && let Err(error) = self.acquire_voice_grant()
        {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        self.begin_turn();
        // A local dictation contributes its typed action outcome only. The
        // objective is shared with live exchanges and later conversation.
        if !matches!(instant, Some(Update::Ready(Action::Text(_)))) {
            self.context.set_objective(self.turn_id, text.clone());
        }
        self.command_origin = Some(origin);
        self.command_acted = false;
        let reply = match reply {
            Some(CommandReply::Accepted(tx)) => Some(tx),
            Some(CommandReply::Terminal(tx)) => {
                self.terminal = Some(tx);
                None
            }
            None => None,
        };
        self.speech = mic;
        if self.speech.is_none() {
            self.listen();
        }
        let Some(update) = instant else {
            self.prepare_brain(BrainInput::Text(text), reply);
            return;
        };
        self.hud_command = Some(Arc::from(text));
        self.submit_instant(update, reply).await;
    }

    pub(in crate::control::owner) async fn submit_instant(
        &mut self,
        update: Update,
        reply: Option<Reply<()>>,
    ) {
        self.instant_turn = true;
        self.submit(
            Envelope {
                session_id: self.status.session_id.clone(),
                generation_id: self.status.generation_id,
                seq: self.status.next_seq,
                command_id: format!("instant-{}", self.status.next_seq),
                observation_id: self.local_observation_id(),
                scene_revision: self.status.scene_revision,
            },
            update,
            Destination {
                command_reply: reply,
                ..Destination::new(self.proposal_origin())
            },
        )
        .await;
    }

    pub(in crate::control::owner) fn prepare_brain(
        &mut self,
        input: BrainInput,
        reply: Option<Reply<()>>,
    ) {
        self.hud_command = match &input {
            BrainInput::Text(text) => Some(Arc::from(text.as_str())),
            _ => None,
        };
        let mut work = self.work();
        let request = self.config.capture.clone();
        let scene = self.scene();
        let context = self.hud_context();
        let cues = self.feedback();
        self.active_command = None;
        let origin = self.proposal_origin();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.overlay.present_hud(scene, context)).await?;
                cues.send(HudCueKind::Phase(HudPhase::Thinking));
                if work.desktop.capabilities().capture {
                    work.capture(request).await?;
                }
                Ok(input)
            }
            .await;
            (work, Completion::Prompt(origin, reply, result))
        }));
    }

    fn stream_context(&self, deadline: Instant) -> Ctx {
        let mut ctx = self.context(CancellationToken::new());
        if self.models.capabilities.brain_audio_input || self.config.memory.enabled {
            // The transport takes a fixed Instant. For retained streams only the
            // owner can enforce the renewable turn deadline, so park that timer
            // beyond the session lifetime. Dropping either stream cancels it.
            ctx.deadline = Instant::now() + Duration::from_secs(u32::MAX.into());
        } else {
            ctx.deadline = deadline;
        }
        ctx
    }

    pub(in crate::control::owner) fn start_turn(&mut self, prompt: BrainInput) {
        let still_enabled = self.still_enabled();
        let committed = self.proposal_origin();
        if let Some(brain) = &mut self.dialogue
            && brain.dormant
            && brain.still_enabled == still_enabled
            && brain.connected()
        {
            brain.committed = committed;
            brain.dormant = false;
            brain.deadline = self.turn.as_ref().map(|t| t.deadline);
        } else {
            self.dialogue = Some(self.open_brain());
        }
        let brain = self.dialogue.as_mut().unwrap();
        let exchange = brain.exchange;
        brain.enqueue(prompt, self.last.as_ref(), self.status.scene_revision);
        self.emit(SessionFact::ExchangeBound {
            origin: self.proposal_origin(),
            exchange,
        });
    }

    fn open_brain(&mut self) -> Dialogue {
        let (input, mut rx) = mpsc::channel(128);
        let unread_feedback = Arc::new(AtomicUsize::new(0));
        let feedback_drained = Arc::new(Notify::new());
        let deadline = self
            .turn
            .as_ref()
            .map_or_else(|| Instant::now() + self.brain_timeout, |turn| turn.deadline);
        let mut ctx = self.stream_context(deadline);
        ctx.command_origin = self.command_origin;
        self.next_exchange += 1;
        let exchange = ExchangeRef {
            connection_id: ConnectionId(self.next_exchange),
            prompt_epoch: EpochId(0),
            stream_turn: 1,
            exchange_id: self.next_exchange,
        };
        let cancel = ctx.cancellation_token.clone().drop_guard();
        let unread = unread_feedback.clone();
        let drained = feedback_drained.clone();
        let inputs = stream::poll_fn(move |cx| {
            let item = rx.poll_recv(cx);
            if matches!(&item, Poll::Ready(Some(input)) if feedback(input))
                && unread.fetch_sub(1, Ordering::AcqRel) == 1
            {
                drained.notify_one();
            }
            item
        });
        let still_enabled = self.still_enabled();
        let audio = self.audio.clone();
        let snapshot = ExchangeSnapshot {
            handover: Arc::new(
                self.context
                    .handover(CapabilityRole::Brain, ctx.execution_mode),
            ),
            response: ResponseBinding {
                exchange,
                origin: self.proposal_origin(),
            },
            surface: self.binding.reference,
            deadline: Some(deadline),
            playback_precision: audio
                .as_ref()
                .map(|a| a.playback_precision())
                .unwrap_or_default(),
            playback: None,
            tool: None,
        };
        let (projection, events) = ExchangeContext::open(
            snapshot,
            move || audio.as_ref()?.playback_position(),
            || {
                brain::STILL_EXPORT.sync_scope(still_enabled, || {
                    self.models.brain.open(ctx, inputs.boxed())
                })
            },
        );
        Dialogue {
            projection,
            still_enabled,
            playing: None,
            epoch: None,
            memory_reload: None,
            frames: TransmittedObservations::default(),
            baseline: None,
            input,
            events: events.fuse().peekable(),
            pending_feedback: VecDeque::new(),
            unread_feedback,
            feedback_drained,
            pending_audio: VecDeque::new(),
            finishing: 0,
            eof: false,
            deferred: VecDeque::new(),
            stream_generation: self.status.generation_id,
            committed: self.proposal_origin(),
            exchange,
            _cancel: cancel,
            deadline: Some(deadline),
            dormant: false,
        }
    }

    async fn stop_playback(&mut self) {
        self.audio_queue.clear();
        self.clear_playback();
        if let Some(audio) = &self.audio
            && let Err(error) = audio.flush_playback().await
        {
            self.report_error(error);
        }
    }

    fn record_heard_prefix(&mut self) {
        if let Some(playing) = self
            .dialogue
            .as_mut()
            .and_then(|brain| brain.playing.take())
            && let Some(audio) = &self.audio
        {
            audio.interrupted(crate::audio::heard_prefix(
                playing.key,
                playing.submitted,
                audio.playback_position(),
            ));
        }
    }

    async fn barge_in(&mut self) {
        self.record_heard_prefix();
        if let Some(pending) = &mut self.pending {
            if pending.withdraw(None) {
                self.record_outcome(CommandOutcome::Cancelled);
            }
            if let Some(brain) = &mut self.dialogue {
                brain.deferred.clear();
            }
            self.stop_playback().await;
            return;
        }
        if self.models.capabilities.brain_audio_input
            && let Some(mut brain) = self.dialogue.take()
        {
            // The opening PCM is already on this socket. Detach it during
            // cleanup so a drained job cannot reply to a withdrawn tool.
            let microphone = self.speech.take();
            brain.deferred.clear();
            brain.pending_feedback.clear();
            brain.frames = TransmittedObservations::default();
            // The old turn's frame is gone, but the retained connection still
            // requires delivery receipts. Legacy streams never start an epoch.
            if brain.epoch.is_some() {
                brain.frames.begin_epoch(None, self.status.scene_revision);
            }
            brain.finishing = 0;
            // A redirect can retain the existing voice grant, never mint one.
            let voice = self.voice_grant.take();
            if self.interrupt(Running).await.is_ok() {
                self.voice_grant = voice;
                self.begin_turn();
                brain.deadline = self.turn.as_ref().map(|t| t.deadline);
                brain.committed = self.proposal_origin();
                self.dialogue = Some(brain);
                self.speech = microphone;
                if let Err(error) = self.present().await {
                    self.pause_with_error(error).await;
                }
            }
            return;
        }
        self.interrupt_speech().await;
    }

    async fn interrupt_speech(&mut self) {
        self.record_heard_prefix();
        // Local STT owns the start of the next utterance, even after closing
        // the previous HTTP brain.
        let microphone = self.speech.take();
        let state = if microphone.is_some() {
            Listening
        } else {
            Ready
        };
        if self.interrupt(state).await.is_ok() {
            self.speech = microphone;
        }
    }

    pub(in crate::control::owner) fn respond(
        &mut self,
        mut reply: Destination,
        mut result: Result<ResultMsg, ControlError>,
    ) {
        if let Some(lease) = reply.grant.take() {
            self.authority.release(lease.id);
        }
        if reply.external {
            self.external_result(result, reply.inline.map(|image| *image));
            return;
        }
        if !reply.local() && (self.instant_turn || reply.tool.is_some()) {
            match &result {
                Err(ControlError::Model(ModelError::Cancelled)) => {
                    self.record_outcome(CommandOutcome::Cancelled)
                }
                Ok(
                    ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Verified(Evidence {
                        verdict: Verdict::Uncertain { .. },
                        ..
                    }),
                ) => self.record_outcome(CommandOutcome::AppliedUnverified),
                Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. })) => {
                    self.record_outcome(CommandOutcome::Planned)
                }
                Ok(ResultMsg::Nack { .. }) if self.pending.is_some() => {}
                Ok(
                    ResultMsg::Verified(Evidence {
                        verdict: Verdict::Confirmed { .. },
                        ..
                    })
                    | ResultMsg::Executed { .. }
                    | ResultMsg::StillExported { .. }
                    | ResultMsg::Block(BlockOutcome::Completed {
                        completed_steps: 1..,
                    }),
                ) => self.command_acted = true,
                Err(error) => self.record_failure(FailureDetail::from_control(error)),
                _ => self.record_outcome(CommandOutcome::Failed),
            }
        }
        if let Ok(ResultMsg::Executed { timings, .. }) = &mut result {
            timings.queued = reply.queued;
        }
        if let (Some(command_id), Some(brain)) = (reply.tool, &mut self.dialogue)
            && brain.connected()
        {
            // Even refusal must not implicitly upload the clean source or a local error.
            let result = match &result {
                Ok(msg @ ResultMsg::StillExported { .. }) => msg.clone(),
                _ if reply.still => ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into()),
                Ok(msg) => msg.clone(),
                Err(error) => ResultMsg::Failed(error.to_string()),
            };
            let frame = self
                .last
                .as_ref()
                .filter(|_| !reply.still && !matches!(result, ResultMsg::StillExported { .. }));
            brain.enqueue(
                BrainInput::ToolResult { command_id, result },
                frame,
                self.status.scene_revision,
            );
        }
        if let Some(caller) = reply.caller {
            let _ =
                caller.send(result.map(|message| (message, reply.post_frame.map(|frame| *frame))));
        } else if reply.command_reply.is_some() || (self.instant_turn && self.pending.is_none()) {
            let outcome = result.and_then(|msg| match msg {
                ResultMsg::Failed(reason)
                | ResultMsg::AppliedUnverified { reason, .. }
                | ResultMsg::Block(BlockOutcome::Aborted { reason, .. }) => {
                    Err(ControlError::InvalidRequest(reason))
                }
                ResultMsg::Nack { reason, .. } if self.pending.is_none() => {
                    Err(ControlError::InvalidRequest(reason))
                }
                _ => Ok(()),
            });
            if let Some(caller) = reply.command_reply {
                let _ = caller.send(outcome);
            } else if let Err(error) = outcome {
                self.report_error(error);
            }
        }
    }

    async fn brain_error(&mut self, error: DialogueError) {
        let detail = match &error {
            DialogueError::Model(e) => FailureDetail::from_model(e),
            DialogueError::Limit(_) => {
                FailureDetail::new(FailureStage::Brain, FailureKind::Rejected)
            }
        };
        if let Some(pending) = &mut self.pending {
            pending.withdraw(None);
            self.record_failure(detail);
            self.dialogue = None;
            self.stop_playback().await;
            self.report_error(error);
        } else {
            self.pause_failure(error, detail).await;
        }
    }

    pub(in crate::control::owner) async fn brain_event(
        &mut self,
        step: Result<BrainStep, DialogueError>,
    ) {
        let (event, stream) = match step {
            Ok(BrainStep::Cancelled) => {
                self.record_outcome(CommandOutcome::Cancelled);
                if let Some(pending) = &mut self.pending {
                    pending.withdraw(None);
                    self.dialogue = None;
                    self.stop_playback().await;
                } else {
                    let _ = self
                        .interrupt_with(Paused, ModelError::Cancelled.into())
                        .await;
                }
                return;
            }
            Ok(BrainStep::Event(event, origin)) => (event, origin),
            Ok(BrainStep::Reject(envelope, origin, still)) => {
                self.respond(
                    Destination {
                        tool: Some(envelope.command_id),
                        still,
                        ..Destination::new(origin.proposal)
                    },
                    Ok(self.nack("Too many queued updates")),
                );
                return;
            }
            Err(error) => {
                self.brain_error(error).await;
                return;
            }
        };
        let origin = stream.proposal;
        let exchange = stream.exchange;
        if matches!(event, BrainEvent::Update { ref update, .. }
            if !matches!(update, Update::Cancelled(_) | Update::Ready(Action::Stop)))
            && self.spending_limit_reached()
        {
            self.pause_with_error("Session spending limit reached")
                .await;
            return;
        }
        let event = match event {
            BrainEvent::FrameReceipt { epoch, delivery } => {
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch != Some(epoch)
                    || delivery.source.surface_id != self.binding.reference.surface_id
                    || delivery.recipient
                        != crate::models::FrameRecipient::Inference(brain.exchange)
                    || brain.baseline.is_some_and(|base| {
                        base.frame.stream_generation == delivery.frame.stream_generation
                            && delivery.frame.sequence <= base.frame.sequence
                    })
                {
                    return;
                }
                let Some(ack) =
                    delivery.inference_ack(brain.exchange, delivery.frame, brain.baseline)
                else {
                    return;
                };
                if delivery.acknowledged_baseline.is_none() {
                    brain.baseline = Some(delivery);
                }
                self.emit(SessionFact::ViewDelivered {
                    view_id: crate::desktop::ViewId(delivery.frame.sequence),
                    delivery,
                });
                BrainEvent::FrameDelivery {
                    epoch,
                    delivery: ack,
                }
            }
            event => event,
        };
        match event {
            BrainEvent::FrameReceipt { .. } => unreachable!(),
            BrainEvent::InputTranscript(text) => {
                if self.permits(&origin) && self.context.objective.is_none() {
                    self.context.set_objective(
                        self.turn_id,
                        text.chars()
                            .take(SessionMemory::MAX_CHARS)
                            .collect::<String>(),
                    );
                }
            }
            BrainEvent::FrameDelivery { epoch, delivery } => {
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch == Some(epoch) {
                    let revision = self.status.scene_revision;
                    let skipped = self.last.as_ref().filter(|frame| {
                        matches!(delivery, crate::frame::FrameDelivery::Unchanged { observation_id, .. }
                            if observation_id == frame.observation_id && brain.frames.visible_id(observation_id, revision).is_none())
                    });
                    brain.frames.acknowledge(delivery);
                    if let Some(frame) = skipped
                        && brain
                            .frames
                            .visible_id(frame.observation_id, revision)
                            .is_some()
                    {
                        // Count the actual RGBA payload suppressed before encoding.
                        self.bytes_avoided += frame.frame.as_raw().len() as u64;
                    }
                }
            }
            BrainEvent::EpochStarted {
                connection_id,
                prompt_epoch,
            } => {
                let brain = self.dialogue.as_mut().unwrap();
                let started = PromptEpoch {
                    connection_id,
                    prompt_epoch,
                };
                if brain.epoch != Some(started) {
                    brain
                        .frames
                        .begin_epoch(self.last.as_ref(), self.status.scene_revision);
                    if brain
                        .epoch
                        .is_some_and(|old| old.connection_id != connection_id)
                    {
                        brain.exchange.stream_turn = 1;
                    }
                    brain.epoch = Some(started);
                    brain.baseline = None;
                    brain.exchange.connection_id = connection_id;
                    brain.exchange.prompt_epoch = prompt_epoch;
                    brain.flush_memory();
                    let exchange = brain.exchange;
                    if let Some(summary) = self.replacement_summary.take() {
                        self.context.finish_flush(&summary);
                    }
                    if self.permits(&origin) {
                        self.emit(SessionFact::ExchangeBound { origin, exchange });
                    }
                    if matches!(self.input_use, InputUse::Pointing(_)) {
                        self.remote.hint = None;
                        self.input_use = InputUse::Free;
                        if let Err(error) = self.paint_pointing().await {
                            self.report_error(error);
                        }
                    }
                }
            }
            BrainEvent::BarrierReady(rotation) => {
                // The socket can revoke a grant without emitting a turn event.
                // Recheck each offer. An empty input queue excludes a queued grant.
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch == Some(rotation.epoch())
                    && brain.idle()
                    && brain.pending_audio.is_empty()
                    && brain.input.capacity() == brain.input.max_capacity()
                    && self.job.is_none()
                    && self.pending.is_none()
                    && self.active_command.is_none()
                    && !self.has_partial
                    && self.playback.is_none()
                    && self.audio_queue.is_empty()
                    && !self.audio.as_ref().is_some_and(|audio| audio.is_playing())
                {
                    let _ = brain.input.try_send(BrainInput::RotateEpoch(rotation));
                }
            }
            BrainEvent::Update { envelope, update } => {
                if matches!(update, Update::Cancelled(_))
                    && self
                        .dialogue
                        .as_mut()
                        .is_some_and(|brain| brain.prune(&envelope))
                {
                    self.deferred_withdrawn();
                    return;
                }
                if matches!(update, Update::Cancelled(_))
                    && let Some(pending) = &mut self.pending
                {
                    if pending.withdraw(Some(&envelope.command_id)) {
                        self.record_outcome(CommandOutcome::Cancelled);
                    }
                    return;
                }
                let tool = (!matches!(
                    update,
                    Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_)
                ))
                .then(|| envelope.command_id.clone());
                self.submit(
                    envelope,
                    update,
                    Destination {
                        tool,
                        exchange: Some(exchange),
                        ..Destination::new(origin)
                    },
                )
                .await;
            }
            BrainEvent::Audio(pcm) => {
                if self.audio.is_none() {
                    return;
                }
                let queued_samples: usize = self.audio_queue.iter().map(|(_, pcm)| pcm.len()).sum();
                if self.audio_queue.len() >= MAX_AUDIO_CHUNKS
                    || queued_samples.saturating_add(pcm.len()) > MAX_AUDIO_SAMPLES
                {
                    self.brain_error(DialogueError::Limit("Too many queued audio chunks"))
                        .await;
                    return;
                }
                self.audio_queue.push_back((exchange.stream_turn, pcm));
                self.start_playback();
            }
            BrainEvent::Finished => {
                if matches!(self.input_use, InputUse::Pointing(_)) {
                    self.retire_pointing();
                    if let Err(error) = self.paint_pointing().await {
                        self.report_error(error);
                    }
                }
                let brain = self.dialogue.as_mut().unwrap();
                if brain.dormant && brain.eof {
                    self.dialogue = None;
                } else {
                    brain.finishing += 1;
                }
            }
            BrainEvent::Interrupted => {
                let brain = self.dialogue.as_mut().unwrap();
                brain.advance_finished_turns();
                brain.exchange.stream_turn += 1;
                self.barge_in().await;
            }
            BrainEvent::ToolWithdrawn {
                command_id,
                turn_id,
            } => {
                let Some(brain) = &mut self.dialogue else {
                    return;
                };
                let authority = &brain.committed;
                if authority.session_id != self.status.session_id
                    || authority.generation_id != self.status.generation_id
                {
                    return;
                }
                let tool = ToolCall {
                    command_id,
                    origin,
                    exchange: Some(ExchangeRef {
                        stream_turn: turn_id,
                        ..exchange
                    }),
                };
                if let Some(pending) = &mut self.pending
                    && pending.matches_withdrawal(&tool)
                {
                    pending.withdraw(None);
                    self.record_outcome(CommandOutcome::Cancelled);
                    return;
                }
                if self.active_command.as_ref() == Some(&tool) {
                    // Sibling calls in the same turn still need their own results.
                    brain.deferred.retain(|step| {
                        !step.envelope().is_some_and(|(e, queued_turn)| {
                            queued_turn == turn_id && e.command_id == tool.command_id
                        })
                    });
                    brain.deadline = self.turn.as_ref().map(|t| t.deadline);
                    self.cancel_work();
                    self.audio_queue
                        .retain(|(chunk_turn, _)| *chunk_turn != turn_id);
                    let stop_audio = self.playing_turn == Some(turn_id);
                    if stop_audio {
                        self.clear_playback();
                    }
                    if self
                        .drain_cancelled(stop_audio, ModelError::Cancelled.into())
                        .await
                        .is_err()
                    {
                        let _ = self.interrupt(Paused).await;
                    } else {
                        self.start_playback();
                        self.feedback().send(HudCueKind::ActionFinished);
                    }
                    return;
                }
                let queued = brain.deferred.len();
                brain.deferred.retain(|step| {
                    !step.envelope().is_some_and(|(e, queued_turn)| {
                        queued_turn == turn_id
                            && e.command_id == tool.command_id
                            && e.session_id == authority.session_id
                            && e.generation_id == authority.generation_id
                    })
                });
                if brain.deferred.len() != queued {
                    self.deferred_withdrawn();
                }
            }
            BrainEvent::TextDelta(text) => {
                if let Some(turn) = self.turn.as_mut().filter(|turn| turn.origin == origin) {
                    turn.answer.extend(text.chars().take(
                        SessionMemory::MAX_CHARS.saturating_sub(turn.answer.chars().count()),
                    ));
                }
                let _ = self.events.send(SessionEvent::Text(text));
            }
        }
    }

    fn playback_key(&self) -> PlaybackKey {
        static NEXT_OUTPUT: AtomicU64 = AtomicU64::new(1);
        PlaybackKey {
            epoch: self
                .dialogue
                .as_ref()
                .and_then(|brain| brain.epoch)
                .map(|e| e.prompt_epoch)
                .unwrap_or_default(),
            output_id: OutputId(NEXT_OUTPUT.fetch_add(1, Ordering::Relaxed)),
        }
    }

    pub(in crate::control::owner) fn speak_final(&mut self, text: &str) {
        use crate::models::voice_output;
        let brain_audio = self.models.capabilities.brain_audio_output;
        let (Some(output), Some(audio)) = (self.runtime.voice_output.clone(), self.audio.clone())
        else {
            return;
        };
        if !voice_output::eligible(true, brain_audio, text) {
            return;
        }
        let key = self.playback_key();
        let text = text.to_owned();
        // Owner drops this future on interruption, just like queued Brain audio.
        self.playback = Some(Box::pin(async move {
            if let Err(_error) = voice_output::play_final(
                Some(output.as_ref()),
                brain_audio,
                &text,
                audio.as_ref(),
                key,
            )
            .await
            {
                tracing::warn!(
                    target: "deskdive::control::owner::dialogue",
                    "voice_output_unavailable"
                );
            }
            Ok(())
        }));
    }

    pub(in crate::control::owner) fn start_playback(&mut self) {
        if self.playback.is_none()
            && let Some((turn_id, pcm)) = self.audio_queue.pop_front()
            && let Some(audio) = self.audio.clone()
        {
            self.playing_turn = Some(turn_id);
            let key = self.playback_key();
            let brain = self.dialogue.as_mut().expect("queued brain audio");
            let epoch = brain.epoch.map(|e| e.prompt_epoch).unwrap_or_default();
            if brain
                .playing
                .as_ref()
                .is_none_or(|p| p.turn != turn_id || p.key.epoch != epoch)
            {
                brain.playing = Some(Playing {
                    turn: turn_id,
                    key,
                    submitted: 0,
                });
            }
            let playing = brain.playing.as_mut().unwrap();
            playing.submitted += pcm.len();
            let key = playing.key;
            self.playback = Some(Box::pin(
                async move { audio.play_keyed_24k(key, pcm).await },
            ));
        }
    }

    pub(in crate::control::owner) fn draining_audio(&self) -> bool {
        self.dialogue
            .as_ref()
            .is_some_and(|brain| brain.finishing > 0 && brain.idle())
            && self.job.is_none()
            && self.pending.is_none()
            && self.playback.is_none()
            && self.audio.as_ref().is_some_and(|audio| audio.is_playing())
    }

    pub(in crate::control::owner) async fn finish_if_idle(&mut self) -> bool {
        if self.remote.active() {
            return false;
        }
        if let Some(brain) = &self.dialogue
            && !brain.dormant
        {
            if brain.pending_feedback.len() > MAX_PENDING_FEEDBACK {
                self.brain_error(DialogueError::Limit("Too many pending responses"))
                    .await;
                return false;
            }
            if brain.finishing == 0 || !brain.idle() {
                return false;
            }
        } else if self.turn.is_none() {
            return false;
        }
        if self.job.is_some() || self.pending.is_some() || self.playback.is_some() {
            return false;
        }
        if self.draining_audio() {
            return true;
        }
        // Standalone submissions keep the client's observation, work generation
        // and progress guard across calls, including a series of queued steps.
        if !self.instant_turn && self.dialogue.as_ref().is_none_or(|brain| brain.dormant) {
            self.settle_turn().await;
            return false;
        }
        // Keep the epoch channel available for local memory reloads between turns.
        if (self.models.capabilities.brain_audio_input || self.config.memory.enabled)
            && self
                .dialogue
                .as_ref()
                .is_some_and(|brain| brain.epoch.is_some() && brain.connected())
        {
            self.clear_turn();
            let brain = self.dialogue.as_mut().unwrap();
            brain.advance_finished_turns();
            brain.playing = None;
            brain.pending_audio.clear();
            brain.dormant = true;
            brain.deadline = None;
            self.progress = gate::ProgressGuard::default();
        } else if self.dialogue.is_some() {
            // The recognizer owns the next utterance, even as the old turn ends.
            let microphone = self.speech.take();
            self.retire_generation();
            self.speech = microphone;
        } else if self.instant_turn {
            self.status.generation_id += 1;
            self.repeats.reset();
            self.progress = gate::ProgressGuard::default();
            self.hud_command = None;
        }
        self.instant_turn = false;
        self.settle_turn().await;
        false
    }
}

impl Owner {
    pub(in crate::control) fn listen(&mut self) {
        if self.muted {
            return;
        }
        let Some(audio) = self.audio.clone() else {
            return;
        };
        if !self.models.capabilities.speech_input {
            return;
        }
        let duplex = self.models.capabilities.brain_audio_input;
        let events = self.events.clone();
        let pcm = audio
            .capture_16k()
            .inspect(move |chunk| {
                if let Err(error) = chunk {
                    tracing::warn!(
                        target: "deskdive::control::owner::dialogue",
                        "microphone_stopped"
                    );
                    let _ = events.send(SessionEvent::Error(error.to_string()));
                }
            })
            .take_while(|chunk| futures::future::ready(chunk.is_ok()))
            .filter_map(|chunk| futures::future::ready(chunk.ok()))
            .boxed();
        let ctx = self.context(CancellationToken::new());
        let (signal, stop) = mpsc::channel(1);
        self.speech = Some(Microphone {
            _cancel: ctx.cancellation_token.clone().drop_guard(),
            started_in: None,
            check: None,

            onset: SpeechOnset::default(),
            stop,
            events: SPEECH_STOP.sync_scope(signal, || {
                crate::models::speech::open_microphone(
                    self.models.speech.as_ref(),
                    ctx,
                    pcm,
                    &self.config,
                    None,
                    (!duplex).then_some(audio),
                )
            }),
        });
        if self.status.state == Ready {
            self.status.state = Listening;
        }
    }

    pub(in crate::control::owner) fn partial(&mut self, text: String) {
        if self.status.state != Listening || (text.is_empty() && !self.has_partial) {
            return;
        }
        self.has_partial = !text.is_empty();
        self.feedback().send(HudCueKind::Partial(text));
    }

    fn check_address(&mut self, check_text: String, command_text: String) {
        if command_text.trim().is_empty() {
            return;
        }
        let token = CancellationToken::new();
        let mut ctx = self.context(token.clone());
        ctx.command_origin = Some(CommandOrigin::CommittedSpeech);
        let origin = self.provisional_origin();
        let mic = self.speech.as_mut().unwrap();
        let deadline = ctx.deadline;
        let decision = self.models.decider.addressability_with_context(
            ctx,
            check_text,
            self.context.decider_projection().to_vec(),
        );
        let cancel = token.drop_guard();
        mic.check = Some(Box::pin(async move {
            let _cancel = cancel;
            let accepted = matches!(
                tokio::time::timeout_at(deadline, decision).await,
                Ok(Ok(
                    AddressabilityVerdict::Command | AddressabilityVerdict::Uncertain
                ))
            );
            VoiceInput::Decided {
                origin,
                text: command_text,
                accepted,
            }
        }));
    }

    pub(in crate::control::owner) async fn speech_event(&mut self, input: VoiceInput) {
        let event = match input {
            VoiceInput::Raw(Some(Ok(SpeechEvent::EmergencyStop))) => {
                let _ = self.interrupt(Terminated).await;
                return;
            }
            VoiceInput::Raw(event) => event,
            VoiceInput::Decided {
                origin,
                text,
                accepted,
            } => {
                if !accepted
                    || origin != self.provisional_origin()
                    || !self.authority.is_active()
                    || self.status.state == Reviewing
                    || (self.voice_grant.is_none() && self.authority.current_owner().is_some())
                {
                    return;
                }
                if brain::is_disabled(&self.models.brain) {
                    self.command(CommandOrigin::CommittedSpeech, text, None)
                        .await;
                    return;
                }
                if self.status.state == Running
                    || self.job.is_some()
                    || (self.desktop.capabilities().capture && instant::parse(&text).is_some())
                {
                    self.command(CommandOrigin::CommittedSpeech, text, None)
                        .await;
                } else {
                    if self.acquire_voice_grant().is_err() {
                        return;
                    }
                    self.begin_turn();
                    self.context.set_objective(self.turn_id, text.clone());
                    self.command_acted = false;
                    self.command_origin = Some(CommandOrigin::CommittedSpeech);
                    self.status.state = Running;
                    self.prepare_brain(BrainInput::Text(text), None);
                }
                return;
            }
        };
        if matches!(self.status.state, Running | Reviewing)
            && let Some(Ok(speech)) = &event
        {
            if let SpeechEvent::Partial(text) | SpeechEvent::Final(text) = speech {
                match addressed(&self.config, text)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(text)
                    .trim()
                    .trim_end_matches(['.', '!', '。', '！'])
                    .to_lowercase()
                    .as_str()
                {
                    "stop"
                    | "emergency stop"
                    | "停止"
                    | "停"
                    | "стоп"
                    | "остановись"
                    | "экстренная остановка" => {
                        let _ = self.interrupt(Terminated).await;
                        return;
                    }
                    "cancel" | "取消" | "отмена" | "отмени" | "отменить" => {
                        let _ = self.interrupt(Paused).await;
                        return;
                    }
                    _ => {}
                }
            }
            if self.status.state == Reviewing {
                self.speech.as_mut().unwrap().check = None;
                return;
            }
        }
        let prompt = match event {
            Some(Ok(SpeechEvent::Partial(text))) => {
                let generation = self.status.generation_id;
                let mic = self.speech.as_mut().unwrap();
                if *mic.started_in.get_or_insert(generation) != generation {
                    return;
                }
                let command = addressed(&self.config, &text)
                    .unwrap_or_default()
                    .to_owned();
                self.partial(command);
                return;
            }
            Some(Ok(SpeechEvent::Final(text))) => {
                self.partial(String::new());
                let mic = self.speech.as_mut().unwrap();
                if mic
                    .started_in
                    .take()
                    .is_some_and(|generation| generation != self.status.generation_id)
                {
                    mic.check = None;
                    return;
                }
                let command = addressed(&self.config, &text)
                    .unwrap_or_default()
                    .to_owned();
                if RememberIntent::parse(&command).is_some() || dictation(&command).is_some() {
                    mic.check = None;
                    self.record_heard_prefix();
                    self.command(CommandOrigin::CommittedSpeech, command, None)
                        .await;
                } else {
                    self.check_address(text, command);
                }
                return;
            }
            Some(Ok(SpeechEvent::SpeechEnded)) => {
                let mic = self.speech.as_mut().unwrap();
                mic.started_in = None;
                mic.check = None;
                self.partial(String::new());
                return;
            }
            Some(Ok(SpeechEvent::Audio(pcm)))
                if self.models.capabilities.brain_audio_input && !self.config.wake_enabled =>
            {
                if self.dialogue.as_ref().is_some_and(|brain| !brain.dormant)
                    && self.spending_limit_reached()
                {
                    self.pause_with_error("Session spending limit reached")
                        .await;
                    return;
                }
                let audio_playing = self.audio.as_ref().is_some_and(|audio| audio.is_playing());
                if self.job.is_none()
                    && self.playback.is_none()
                    && !audio_playing
                    && let Some(brain) = &mut self.dialogue
                    && brain.finished_now()
                {
                    brain.finishing = brain.finishing.max(1);
                    let _ = self.finish_if_idle().await;
                }
                if let Some(brain) = &mut self.dialogue
                    && !brain.dormant
                    && !brain.eof
                    && matches!(
                        self.authority.current_owner(),
                        None | Some(crate::control::GrantOwner::Voice)
                    )
                {
                    brain.send_audio(pcm);
                    return;
                }
                let gate = &mut self.speech.as_mut().unwrap().onset;
                if audio_playing {
                    *gate = SpeechOnset::default();
                    return;
                }
                let Some(onset) = gate.push(pcm) else {
                    return;
                };
                if self.voice_grant.is_none() && self.authority.current_owner().is_some() {
                    return;
                }
                self.partial(String::new());
                if self.job.is_some() || self.dialogue.as_ref().is_some_and(|brain| !brain.dormant)
                {
                    let microphone = self.speech.take();
                    if self.interrupt(Running).await.is_err() {
                        return;
                    }
                    self.speech = microphone;
                }
                if self.acquire_voice_grant().is_err() {
                    return;
                }
                self.begin_turn();
                BrainInput::Audio(onset)
            }
            Some(Ok(SpeechEvent::SpeechStarted)) => {
                self.partial(String::new());
                self.speech.as_mut().unwrap().check = None;
                if self.status.state == Running && !self.config.wake_enabled {
                    self.interrupt_speech().await;
                }
                if let Some(mic) = &mut self.speech {
                    mic.started_in = Some(self.status.generation_id);
                }
                return;
            }
            Some(Err(ModelError::DeadlineExceeded)) => {
                self.partial(String::new());
                self.speech = None;
                self.listen();
                return;
            }
            None | Some(Err(_)) => {
                self.partial(String::new());
                if let Some(Err(_)) = event {
                    tracing::warn!(
                        target: "deskdive::control::owner::dialogue",
                        "voice_input_stopped"
                    );
                }
                self.speech = None;
                if self.status.state == Listening {
                    self.status.state = Ready;
                    let _ = self.present().await;
                }
                return;
            }
            _ => return,
        };
        self.command_acted = false;
        self.command_origin = None;
        self.status.state = Running;
        self.prepare_brain(prompt, None);
    }
}
