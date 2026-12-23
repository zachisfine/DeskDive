use super::*;

impl Session {
    pub(super) async fn start(
        &mut self,
        destination: &Destination,
        prompt_epoch: EpochId,
    ) -> Result<(), ModelError> {
        let connection_id = next_connection();
        self.surface = self.snapshot().map(|s| s.surface);
        self.epoch = Some(PromptEpoch {
            connection_id,
            prompt_epoch,
        });
        if let Destination::Brain(events) = destination {
            events
                .emit(BrainEvent::EpochStarted {
                    connection_id,
                    prompt_epoch,
                })
                .await?;
        }
        // The stream producer can run ahead of the receiver. Let Owner install
        // the new socket identity before accepting a response or an image.
        if self.owner.is_some() {
            tokio::task::yield_now().await;
            self.bind_response();
        }
        if self.latest.is_some() {
            self.pacer.request(CapturePriority::Inference);
        }
        Ok(())
    }

    pub(super) fn snapshot(&self) -> Option<ExchangeSnapshot> {
        self.owner.as_ref()?.latest()
    }

    pub(super) fn bind_response(&mut self) {
        if self.active.is_none()
            && let Some(state) = self.snapshot()
            && Some(state.surface) == self.surface
            && let Some(epoch) = self.epoch
            && state.response.exchange.connection_id == epoch.connection_id
            && state.response.exchange.prompt_epoch == epoch.prompt_epoch
            && state.response.exchange.stream_turn == self.turns_ended + 1
            && state.deadline.is_some()
        {
            if self.playback.draining.is_some() {
                self.playback = Playback::default();
            }
            self.active = Some(state.response);
        }
    }

    pub(super) fn eligible(&self) -> bool {
        self.owner.is_none()
            || self.snapshot().is_some_and(|s| {
                Some(s.surface) == self.surface && self.active.as_ref() == Some(&s.response)
            })
    }

    fn exchange(&self) -> ExchangeRef {
        if let Some(binding) = &self.active {
            return binding.exchange;
        }
        // Standalone streams have socket-local delivery receipts only.
        ExchangeRef {
            connection_id: self
                .epoch
                .map_or(crate::models::ConnectionId(0), |e| e.connection_id),
            prompt_epoch: self.epoch.map_or(EpochId::default(), |e| e.prompt_epoch),
            stream_turn: self.turns_ended + 1,
            exchange_id: 0,
        }
    }

    fn has_interruptible_output(&self) -> bool {
        self.active_response.is_some()
            || !self.pending.is_empty()
            || self.visual.is_some()
            || self.speaking
            || self.snapshot().is_some_and(|s| {
                s.playback.is_some() && self.playback.draining.as_ref() == Some(&s.response)
            })
    }

    pub(super) fn playback_report(&mut self, interrupted: bool) -> Option<Outbound<'_>> {
        let state = self.snapshot()?;
        if self.active.as_ref().or(self.playback.draining.as_ref()) != Some(&state.response)
            || (self.playback.draining.is_some() && state.playback.is_none())
        {
            self.playback = Playback::default();
            return None;
        }
        let key = state.playback?;
        if key.epoch != state.response.exchange.prompt_epoch {
            return None;
        }
        self.playback
            .report(self.owner.as_ref()?, key, self.capabilities, interrupted)
    }

    fn uploaded(&mut self) {
        self.usage.record_image();
        self.images += 1;
        if self.images >= IMAGE_BUDGET {
            self.request_rotation(EpochRotationReason::ImageBudget);
        }
    }

    async fn flush_image(
        &mut self,
        ctx: &Ctx,
        destination: &Destination,
        connection: &mut Connection,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
    ) -> Result<bool, ModelError> {
        loop {
            let deadline = self
                .visual
                .as_ref()
                .map_or(ctx.deadline, |wait| wait.deadline);
            tokio::select! {
                biased;
                // A partial write cannot be skipped or retried on this socket.
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(ModelError::Transport("frame_delivery_timeout".into()));
                }
                progress = socket_progress(&mut connection.socket) => match progress? {
                    Progress::Flushed => {
                        self.uploaded();
                        return Ok(true);
                    }
                    Progress::Incoming(packet) => {
                        match self.handle_incoming(ctx, destination, connection, packet, true).await? {
                            Some(false) => {}
                            Some(true) => return Ok(false),
                            None => return Err(ModelError::Transport("WebSocket closed during image upload".into())),
                        }
                    }
                },
                // Keep capture moving for up to one second of 16 kHz audio.
                // Leave non-audio commands in FIFO order for the main loop.
                Some(BrainInput::Audio(_)) = Pin::new(&mut *input).peek(), if self.buffered_mic.len() < 16_000 => {
                    if let Some(BrainInput::Audio(pcm)) = input.next().await {
                        self.buffered_mic.extend(pcm);
                    }
                }
            }
        }
    }

    pub(super) async fn publish(
        &mut self,
        ctx: &Ctx,
        destination: &Destination,
        connection: &mut Connection,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
        frame: EncodedFrame,
    ) -> Result<(), ModelError> {
        let EncodedFrame {
            exchange,
            offered,
            id,
            revision,
            view,
            data,
        } = frame;
        let clear = matches!(view, View::Clear);
        if clear && self.surface != self.snapshot().map(|s| s.surface) {
            return Ok(());
        }
        if !clear
            && (exchange != self.exchange()
                || !self.eligible()
                || self
                    .visual
                    .as_ref()
                    .is_some_and(|wait| wait.offered != Some(offered))
                || (matches!(view, View::Mark { .. })
                    && self
                        .clean_source
                        .as_ref()
                        .is_none_or(|s| (s.id, s.revision) != (id, revision))))
        {
            return Ok(());
        }
        if matches!(view, View::Mark { .. })
            && matches!(self.pointing.front(), Some((_, _, Some(_))))
        {
            // Owner has already replaced this cue (including hint -> physical F8).
            // Keep both edges when a short hold has already ended.
            return Ok(());
        }
        let data = match data {
            Err(_)
                if self
                    .visual
                    .as_ref()
                    .is_some_and(|w| w.offered == Some(offered)) =>
            {
                return self
                    .resume_visual(ctx, connection, Some(RefusalCode::FrameDeliveryUnavailable))
                    .await;
            }
            other => other?,
        };
        let delivery = FrameDelivery {
            recipient: FrameRecipient::Inference(exchange),
            frame: offered,
            source: ObservationRef {
                surface_id: self.surface.map_or(0, |s| s.surface_id),
                observation_id: id.try_into().map_err(|_| invalid_response())?,
            },
            view: match view {
                View::Mark { .. } => FrameView::Decorated,
                View::Screen { .. } => FrameView::Clean,
                View::Clear => FrameView::CleanPostPointing,
            },
            acknowledged_baseline: if data.is_none() {
                self.baseline.map(|b| b.frame)
            } else {
                None
            },
        };
        if let Some(data) = data {
            connection.enqueue_image(ctx, data).await?;
            if !self
                .flush_image(ctx, destination, connection, input)
                .await?
            {
                return Ok(());
            }
        } else {
            self.usage.record_skipped_frame();
        }
        if !self.eligible() || exchange != self.exchange() {
            return Ok(());
        }
        if let View::Mark { clean } = view {
            self.marked_source = Some((id, revision, clean));
            return self.delivered(destination, delivery, None).await;
        }
        self.marked_source = None;
        let Some(ack) = delivery.inference_ack(exchange, offered, self.baseline) else {
            return Ok(());
        };
        let ready = self.visual.as_ref().map_or(Ok(false), |wait| {
            wait.ready(self.active.as_ref(), revision, delivery, self.baseline)
        });
        if let View::Screen { digest, source } = view {
            self.clean_source = Some(source);
            self.digest = Some(digest);
            self.pacer.feedback(FrameAck::Delivered(offered));
        }
        if let crate::frame::FrameDelivery::Unchanged {
            last_sent_observation_id,
            ..
        } = ack
        {
            self.scene.observation_id = Some(last_sent_observation_id);
        } else {
            self.baseline = Some(delivery);
            self.gate.mark_sent(id);
            self.scene.observation_id = Some(id);
            self.scene.revision = revision;
        }
        self.delivered(destination, delivery, Some(ack)).await?;
        if self.epoch.is_none() {
            self.awaiting_turn = true;
        }
        match ready {
            Ok(false) => Ok(()),
            result => self.resume_visual(ctx, connection, result.err()).await,
        }
    }

    async fn delivered(
        &mut self,
        destination: &Destination,
        delivery: FrameDelivery,
        legacy: Option<crate::frame::FrameDelivery>,
    ) -> Result<(), ModelError> {
        if let (Some(epoch), Destination::Brain(events)) = (self.epoch, destination) {
            if self.owner.is_some() {
                events
                    .emit(BrainEvent::FrameReceipt { epoch, delivery })
                    .await?;
            } else if let Some(delivery) = legacy {
                events
                    .emit(BrainEvent::FrameDelivery { epoch, delivery })
                    .await?;
            }
        }
        Ok(())
    }

    fn request_rotation(&mut self, reason: EpochRotationReason) {
        if let Some(PromptEpoch {
            connection_id,
            prompt_epoch,
        }) = self.epoch
        {
            self.rotation.get_or_insert(EpochRotation {
                connection_id,
                prompt_epoch,
                reason,
            });
        }
    }

    pub(super) fn can_upload(&self) -> bool {
        self.capabilities.image_ready(self.audio, self.text_input)
    }

    pub(super) fn quiet(&self) -> bool {
        !self.awaiting_turn
            && self.visual.is_none()
            && !self.audio_pending
            && self.pending_interrupted.is_empty()
            && self.pending.is_empty()
            && self.deferred_tools.is_empty()
            && self.encoding.is_empty()
            && self.pointing.is_empty()
            && (self.latest.is_none() || !self.can_upload())
    }

    fn revoke(&mut self) {
        self.offer = None;
        self.granted = false;
    }

    fn next_sequence(&mut self) -> FrameSequence {
        self.sequence += 1;
        FrameSequence {
            stream_generation: self.exchange().connection_id.0,
            sequence: self.sequence,
        }
    }

    pub(super) fn queue_frame(&mut self, observation: Observation, revision: u64) {
        if !self.capabilities.vision || observation.observation_id == 0 || !self.eligible() {
            return;
        }
        if let Some(wait) = &self.visual
            && !wait.target.accepts(&observation)
        {
            return;
        }
        if self.latest.replace((observation, revision)).is_some() {
            let skipped = self.next_sequence();
            self.pacer.feedback(FrameAck::Skipped(skipped));
        }
        self.pacer.request(if self.visual.is_some() {
            CapturePriority::VerificationOrContinuation
        } else {
            CapturePriority::Inference
        });
    }

    // Edges bypass the static-scene gate. Only the usual successful dispatch
    // path above can acknowledge either the mark or its clean replacement.
    pub(super) fn admit_pointing(&mut self, edge: u32) {
        while let Some((source, revision, position)) = self.pointing.pop_front() {
            let id = source.observation_id;
            let (view, pixels) = match position {
                Some(_)
                    if self
                        .clean_source
                        .as_ref()
                        .is_some_and(|s| s.matches(&source, revision)) =>
                {
                    (
                        View::Mark {
                            clean: source.frame.clone(),
                        },
                        source.frame,
                    )
                }
                None => {
                    let Some((marked_id, marked_revision, clean)) = &self.marked_source else {
                        continue;
                    };
                    if (*marked_id, *marked_revision) != (id, revision) {
                        continue;
                    }
                    (View::Clear, clean.clone())
                }
                _ => continue,
            };
            let offered = self.next_sequence();
            let exchange = self.exchange();
            self.encoding.push(
                async move {
                    let data = async {
                        let pixels = if let Some(point) = position {
                            tokio::task::spawn_blocking(move || pointing_view(&pixels, point))
                                .await
                                .map_err(|_| invalid_response())??
                        } else {
                            pixels
                        };
                        media::realtime_jpeg(pixels, edge).await.map(Some)
                    }
                    .await;
                    EncodedFrame {
                        exchange,
                        offered,
                        id,
                        revision,
                        view,
                        data,
                    }
                }
                .boxed(),
            );
            break;
        }
    }

    fn admit_latest(&mut self, edge: u32) {
        if self.latest.is_none()
            || FramePacer::next_recipient([((), &mut self.pacer)], Instant::now()).is_none()
        {
            return;
        }
        if let Some((observation, revision)) = self.latest.take() {
            let offered = self.next_sequence();
            let exchange = self.exchange();
            if let Some(wait) = &mut self.visual {
                wait.offer(
                    &observation,
                    revision,
                    exchange,
                    self.surface.map_or(0, |s| s.surface_id),
                    offered,
                );
            }
            let decision = self.gate.observe(&observation);
            let digest = xxhash_rust::xxh3::xxh3_128(observation.frame.as_raw());
            let skip = self.marked_source.is_none()
                && self.digest == Some(digest)
                && self
                    .baseline
                    .is_some_and(|base| base.recipient == FrameRecipient::Inference(exchange))
                && !decision.send_frame
                && decision.reason == FrameReason::Unchanged
                && self.scene.revision == revision;
            self.encoding.push(
                async move {
                    EncodedFrame {
                        exchange,
                        offered,
                        id: observation.observation_id,
                        revision,
                        view: View::Screen {
                            digest,
                            source: CleanSource {
                                id: observation.observation_id,
                                revision,
                                bounds: observation.bounds,
                                monitors: observation.monitors,
                                pixels: Arc::downgrade(&observation.frame),
                            },
                        },
                        data: if skip {
                            Ok(None)
                        } else {
                            media::realtime_jpeg(observation.frame, edge)
                                .await
                                .map(Some)
                        },
                    }
                }
                .boxed(),
            );
        }
    }

    pub(super) async fn drain_and_admit(
        &mut self,
        ctx: &Ctx,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
        connection: &mut Connection,
        open: &mut bool,
        next_frame: Instant,
        initial_fresh: bool,
    ) -> Result<(), ModelError> {
        // The timer and queued input can become ready together. Preserve
        // FIFO order across audio and text while refreshing video and deferring
        // tool results until readable server cancellations have settled.
        let mut fresh = initial_fresh;
        loop {
            let mut drained = false;
            for _ in 0..MAX_COALESCED_OBSERVATIONS {
                match tokio::task::unconstrained(input.next()).now_or_never() {
                    None => {
                        drained = true;
                        break;
                    }
                    Some(None) => {
                        *open = false;
                        if !fresh {
                            self.latest = None;
                        }
                        drained = true;
                        break;
                    }
                    Some(Some(BrainInput::Observation {
                        observation,
                        scene_revision,
                    })) => {
                        fresh |= observation.captured_at >= next_frame;
                        self.queue_frame(observation, scene_revision);
                    }
                    Some(Some(BrainInput::ToolResult { command_id, result })) => {
                        self.deferred_tools.push_back((command_id, result));
                        return Ok(());
                    }
                    Some(Some(other)) => self.send_input(ctx, connection, other).await?,
                }
            }
            if drained || self.visual.is_some() {
                self.admit_pointing(connection.vision_max_edge);
                if self.encoding.is_empty() {
                    self.admit_latest(connection.vision_max_edge);
                }
                return Ok(());
            }
            tokio::task::consume_budget().await;
        }
    }

    pub(super) async fn handle_input(
        &mut self,
        ctx: &Ctx,
        input: &mut futures::stream::Peekable<Input<BrainInput>>,
        connection: &mut Connection,
        open: &mut bool,
        next_frame: Option<Instant>,
        item: Option<BrainInput>,
    ) -> Result<(), ModelError> {
        if !matches!(item, Some(BrainInput::RotateEpoch(_))) {
            self.revoke();
        }
        match item {
            Some(BrainInput::Observation {
                observation,
                scene_revision,
            }) => {
                let had_cached = self.latest.is_some();
                let captured_at = observation.captured_at;
                self.queue_frame(observation, scene_revision);
                if !self.can_upload() {
                    return Ok(());
                }
                if let Some(next_frame) = next_frame
                    && self
                        .pacer
                        .due_at(Instant::now())
                        .is_some_and(|due| Instant::now() >= due)
                    && self.encoding.is_empty()
                {
                    if had_cached {
                        self.drain_and_admit(
                            ctx,
                            input,
                            connection,
                            open,
                            next_frame,
                            captured_at >= next_frame,
                        )
                        .await?;
                    } else {
                        self.admit_latest(connection.vision_max_edge);
                    }
                }
            }
            Some(BrainInput::ToolResult { command_id, result }) => {
                self.deferred_tools.push_back((command_id, result));
            }
            Some(other) => self.send_input(ctx, connection, other).await?,
            None => {
                self.latest = None;
                *open = false;
            }
        }
        Ok(())
    }

    fn stage_transcripts(&mut self) {
        if !self.transcript.is_empty() {
            self.staged
                .stage(&BrainInput::Text(std::mem::take(&mut self.transcript)));
        }
        self.staged.answer(&self.answer);
        self.answer.clear();
    }

    pub(super) async fn finish_turn(
        &mut self,
        ctx: &Ctx,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        self.clean_source = None;
        self.done_while_pending = false;
        self.awaiting_turn = false;
        if self.owner.is_some()
            && !self.turn_withdrawn
            && self.eligible()
            && !self.transcript.is_empty()
        {
            events
                .emit(BrainEvent::InputTranscript(std::mem::take(
                    &mut self.transcript,
                )))
                .await?;
        }
        self.stage_transcripts();
        if std::mem::take(&mut self.turn_withdrawn) || self.owner.is_some() {
            // Transcripts and sibling results can arrive after withdrawal.
            self.staged.abort();
        } else if self.pending.is_empty() {
            // Local eviction never requires a socket rotation.
            self.staged.commit(&mut self.folded);
        }
        // A dormant connection may close before the next rotation is granted.
        if self.owner.is_none()
            && let Some(prefix) = self.prefixes.lock().unwrap().get_mut(&ctx.session_id)
        {
            Arc::make_mut(prefix).summary = self.folded.summary();
        }
        self.turns_ended += 1;
        self.malformed_calls = 0;
        if self.active.is_some()
            && self.playback.received != 0
            && (self.capabilities.truncate || self.capabilities.cumulative_ack)
        {
            self.playback.draining = self.active.take();
        } else {
            self.active = None;
            self.playback = Playback::default();
        }
        self.scene = tools::Scene::default();
        self.latest = None;
        self.pacer.cancel();
        events.emit(BrainEvent::Finished).await
    }

    pub(super) async fn send_input(
        &mut self,
        ctx: &Ctx,
        connection: &mut Connection,
        item: BrainInput,
    ) -> Result<(), ModelError> {
        match item {
            BrainInput::FlushEpoch {
                rotation,
                replacement,
            } => {
                if self.epoch == Some(rotation.epoch()) {
                    self.revoke();
                    self.rotation = Some(rotation);
                    self.flush_watermark = Some(self.folded.watermark());
                    self.replacement = Some(replacement);
                }
                return Ok(());
            }
            BrainInput::RotateEpoch(grant) => {
                if self.rotation == Some(grant)
                    && self.epoch == Some(grant.epoch())
                    && self.offer.is_some()
                    && self.quiet()
                {
                    self.granted = true;
                }
                return Ok(());
            }
            BrainInput::Pointing {
                epoch,
                observation,
                scene_revision,
                cue,
            } => {
                if self.epoch == Some(epoch)
                    && cue.observation_id == observation.observation_id
                    && (cue.point.is_none()
                        || self
                            .clean_source
                            .as_ref()
                            .is_some_and(|s| s.matches(&observation, scene_revision)))
                    && self.can_upload()
                {
                    if let Some((last, revision, Some(point))) = self.pointing.back_mut()
                        && last.observation_id == cue.observation_id
                        && *revision == scene_revision
                        && let Some(next) = cue.point
                    {
                        *point = next;
                    } else {
                        self.pointing
                            .push_back((observation, scene_revision, cue.point));
                    }
                }
                return Ok(());
            }
            BrainInput::Observation { .. } => unreachable!("observations use the video encoder"),
            BrainInput::Text(ref text) => {
                self.bind_response();
                if !self.eligible() {
                    return Ok(());
                }
                if self.owner.is_none() {
                    self.staged.stage(&item);
                }
                connection.dispatch(ctx, Outbound::Text(text)).await?;
                self.text_input = true;
            }
            BrainInput::Audio(pcm) => {
                if !self.capabilities.audio_input || pcm.is_empty() || !self.echo.microphone(&pcm) {
                    return Ok(());
                }
                self.bind_response();
                if !self.eligible() {
                    return Ok(());
                }
                connection.dispatch(ctx, Outbound::Audio(pcm)).await?;
                self.audio = true;
                if self.audio_policy != AudioPolicy::Continuous {
                    self.audio_pending = true;
                    return Ok(());
                }
            }
            BrainInput::ToolResult {
                ref command_id,
                ref result,
            } => {
                // Withdrawal can cross an already queued local result.
                let Some((name, _)) = self.pending.get(command_id) else {
                    return Ok(());
                };
                if !self.eligible() {
                    return Ok(());
                }
                let target = PostAction::for_result(name, result, self.scene.observation_id);
                let mut output = result.wire_payload();
                if self.owner.is_none() {
                    self.stage_transcripts();
                    if target.is_some() {
                        // A later interruption discards drafts, never settled facts.
                        let mut settled = StagedTurn::default();
                        settled.stage(&item);
                        settled.commit(&mut self.folded);
                    } else {
                        self.staged.stage(&item);
                    }
                }
                if let Some(target) = target {
                    let state = self.snapshot();
                    let step = state
                        .as_ref()
                        .and_then(|s| s.tool.as_ref())
                        .filter(|(id, step)| {
                            id == command_id
                                && self
                                    .active
                                    .as_ref()
                                    .is_some_and(|a| a.origin == step.origin)
                        })
                        .map(|(_, step)| step.clone());
                    self.clean_source = None;
                    self.scene.observation_id = None;
                    if self.capabilities.vision && (self.owner.is_none() || step.is_some()) {
                        let deadline = state
                            .and_then(|s| s.deadline)
                            .unwrap_or(ctx.deadline)
                            .min(Instant::now() + Duration::from_secs(1));
                        let gemini = self.capabilities.continuation
                            == Some(ContinuationTrigger::ToolResponse);
                        self.visual = Some(VisualWait {
                            command_id: command_id.clone(),
                            target,
                            deadline,
                            step,
                            pending: None,
                            offered: None,
                            answer: gemini.then(|| output.take()),
                        });
                        self.latest = self.latest.take().filter(|(frame, _)| {
                            self.visual
                                .as_ref()
                                .is_some_and(|wait| wait.target.accepts(frame))
                        });
                        if self.latest.is_some() {
                            self.pacer
                                .request(CapturePriority::VerificationOrContinuation);
                        }
                        if gemini {
                            self.awaiting_turn = true;
                            return Ok(());
                        }
                    } else {
                        Self::delivery_failure(&mut output, RefusalCode::FrameDeliveryUnavailable);
                    }
                }
                self.answer_tool(ctx, connection, command_id, output)
                    .await?;
            }
        }
        self.awaiting_turn = true;
        Ok(())
    }

    async fn answer_tool(
        &mut self,
        ctx: &Ctx,
        connection: &mut Connection,
        id: &str,
        output: Value,
    ) -> Result<(), ModelError> {
        let Some((name, _)) = self.pending.remove(id) else {
            return Ok(());
        };
        self.done_while_pending = false;
        connection
            .dispatch(
                ctx,
                Outbound::Answers {
                    items: vec![Answer {
                        id,
                        name: &name,
                        output,
                        correction: false,
                    }],
                    complete: self.pending.is_empty(),
                },
            )
            .await
    }

    pub(super) fn delivery_failure(output: &mut Value, code: RefusalCode) {
        output["frame_delivery"] = json!(code);
        output["retryable"] = json!(false);
    }

    pub(super) async fn resume_visual(
        &mut self,
        ctx: &Ctx,
        connection: &mut Connection,
        failure: Option<RefusalCode>,
    ) -> Result<(), ModelError> {
        let Some(wait) = self.visual.take() else {
            return Ok(());
        };
        if !self.eligible() {
            self.pending.remove(&wait.command_id);
            self.invalidate();
            connection.after_screen = None;
            return Ok(());
        }
        if let Some(code) = failure {
            // Realtime already received the execution result. Keep the delivery
            // failure local rather than issuing a duplicate function output.
            tracing::warn!(
                target: "deskdive::models::exchange::interactive",
                frame_delivery = %json!(code),
                "Post-action screen unavailable"
            );
            self.scene.observation_id = None;
            self.clean_source = None;
            self.latest = None;
            self.encoding.clear();
            self.pacer.cancel();
        }
        if let Some(mut output) = wait.answer {
            if let Some(code) = failure {
                Self::delivery_failure(&mut output, code);
            }
            self.answer_tool(ctx, connection, &wait.command_id, output)
                .await?;
        } else if let Some(trigger) = connection.after_screen.take() {
            connection.send(ctx, trigger).await?;
        }
        Ok(())
    }

    fn remember_id(ids: &mut VecDeque<String>, id: String) {
        if ids.len() == 64 {
            ids.pop_front();
        }
        ids.push_back(id);
    }

    fn ignored_response(&self, id: &str) -> bool {
        self.retired_responses
            .iter()
            .chain(self.pending_interrupted.iter())
            .any(|other| other == id)
    }

    pub(super) fn stale_response(&self, id: Option<&str>) -> bool {
        if self.active.is_some() && !self.eligible() {
            return true;
        }
        match id {
            Some(id) => {
                self.ignored_response(id)
                    || self
                        .active_response
                        .as_deref()
                        .is_some_and(|active| active != id)
            }
            None => {
                self.interrupted
                    && !(self.audio_policy == AudioPolicy::Continuous && self.active.is_some())
            }
        }
    }

    fn account(&mut self, connection: &Connection, usage: &Value) {
        if usage.is_object() {
            self.usage.record(usage);
            connection.billing.settle_usage(usage);
            if crate::context::BudgetAction::live(
                self.capabilities.usage,
                usage["input_tokens"].as_u64().unwrap_or_default(),
                Some(CONTEXT_BUDGET),
            )
            .requires_socket_rotation()
            {
                self.request_rotation(EpochRotationReason::ContextBudget);
            }
        }
    }

    // Terminal usage belongs to its original response even after barge-in.
    // Only the active response can end a turn or issue new tool calls.
    fn retire(
        &mut self,
        connection: &Connection,
        id: Option<String>,
        usage: &Value,
        cancelled: bool,
    ) -> bool {
        if id
            .as_ref()
            .is_some_and(|id| self.retired_responses.contains(id))
        {
            return false;
        }
        self.account(connection, usage);
        if id.is_none() && self.active.is_some() && !self.eligible() {
            return false;
        }
        if let Some(id) = id {
            let stale = self.stale_response(Some(&id));
            self.pending_interrupted.retain(|pending| pending != &id);
            Self::remember_id(&mut self.retired_responses, id);
            if stale {
                return false;
            }
            self.active_response = None;
        } else if cancelled && let Some(id) = self.pending_interrupted.pop_front() {
            Self::remember_id(&mut self.retired_responses, id);
            return false;
        } else if let Some(id) = self.active_response.take() {
            Self::remember_id(&mut self.retired_responses, id);
        }
        true
    }

    pub(super) async fn handle_incoming(
        &mut self,
        ctx: &Ctx,
        destination: &Destination,
        connection: &mut Connection,
        incoming: Option<Value>,
        can_answer: bool,
    ) -> Result<Option<bool>, ModelError> {
        let Some(packet) = incoming else {
            if self.awaiting_turn
                || !self.deferred_tools.is_empty()
                || self.active_response.is_some()
            {
                return Err(ModelError::Transport(
                    "WebSocket closed before turn completed".into(),
                ));
            }
            return Ok(None);
        };
        let mut invalidated = false;
        if self.audio_policy == AudioPolicy::Continuous {
            self.bind_response();
        }
        let events = connection
            .wire
            .decode(packet, &|id| self.stale_response(id))?;
        for event in events {
            if matches!(
                event,
                Event::Audio { .. } | Event::Text(_) | Event::Calls(_) | Event::Interrupted
            ) {
                self.done_while_pending = false;
            }
            match event {
                Event::Rotate => self.request_rotation(EpochRotationReason::ContextBudget),
                Event::Usage(report) => self.account(connection, &report),
                Event::EngineTurn(id) => {
                    if self.capabilities.cumulative_ack && self.eligible() {
                        self.playback.engine_turn = Some(id);
                        self.playback.awaiting_ack = false;
                    }
                }
                Event::PlaybackAccepted(id) => {
                    if self.playback.engine_turn.as_ref() == Some(&id) {
                        self.playback.awaiting_ack = false;
                    }
                }
                Event::Started(id) => {
                    self.bind_response();
                    if (id.is_none() && self.active_response.is_some())
                        || !self.eligible()
                        || id
                            .as_deref()
                            .is_some_and(|id| self.stale_response(Some(id)))
                    {
                        continue;
                    }
                    self.revoke();
                    self.active_response = id;
                    self.interrupted = false;
                    self.awaiting_turn = true;
                    self.speaking = true;
                }
                Event::SpeechStopped => {
                    if self.audio_pending && self.visual.is_none() {
                        self.revoke();
                        connection.dispatch(ctx, Outbound::Respond).await?;
                        self.audio_pending = false;
                        self.awaiting_turn = true;
                    }
                }
                Event::SpeechStarted | Event::Interrupted if self.echo.allows_activity() => {
                    if let Destination::Speech(events) = destination {
                        if !self.speaking {
                            self.speaking = true;
                            events.emit(SpeechEvent::BargeIn).await?;
                        }
                        self.echo.interrupted();
                    } else if let Destination::Brain(events) = destination
                        // Explicit interruptions can follow one another before
                        // turnComplete. A VAD onset is only a hint during output.
                        && (matches!(event, Event::Interrupted)
                            || (!self.interrupted && self.has_interruptible_output()))
                    {
                        self.revoke();
                        self.echo.interrupted();
                        self.speaking = false;
                        self.awaiting_turn = matches!(event, Event::Interrupted);
                        // Sample before Owner flushes playback. No network write
                        // is allowed to stand between retirement and notification.
                        let report = self
                            .playback_report(true)
                            .map(|msg| connection.wire.encode(msg));
                        let cancelled = self.active_response.take();
                        if let Some(id) = &cancelled {
                            Self::remember_id(&mut self.pending_interrupted, id.clone());
                        }
                        connection.after_screen = None;
                        let cancellation = self.capabilities.cancellation;
                        self.interrupt(events, async {
                            if cancellation
                                && let Some(id) = cancelled
                                && let Some(cancel) = connection.wire.cancel(&id)
                            {
                                send(&mut connection.socket, cancel).await?;
                            }
                            if let Some(report) = report {
                                for frame in report.now {
                                    send(&mut connection.socket, frame).await?;
                                }
                            }
                            Ok(())
                        })
                        .await?;
                        invalidated = true;
                    }
                }
                Event::SpeechStarted | Event::Interrupted => {}
                Event::Transcript(text) => {
                    self.revoke();
                    match destination {
                        Destination::Brain(_) => {
                            StagedTurn::append_delta(&mut self.transcript, &text);
                            self.awaiting_turn = true;
                        }
                        Destination::Speech(events) if self.echo.allows_activity() => {
                            if !self.speaking && !text.trim().is_empty() {
                                self.speaking = true;
                                events.emit(SpeechEvent::BargeIn).await?;
                            }
                            if self.speaking && !text.is_empty() {
                                self.transcript.push_str(&text);
                                events
                                    .emit(SpeechEvent::Partial(self.transcript.clone()))
                                    .await?;
                            }
                        }
                        _ => {}
                    }
                }
                Event::Transcribed(text) => {
                    if let Destination::Speech(events) = destination {
                        self.transcript = text;
                        if !self.speaking {
                            self.speaking = true;
                            events.emit(SpeechEvent::SpeechStarted).await?;
                        }
                        self.finish_utterance(events).await?;
                        self.audio_pending = false;
                        self.awaiting_turn = false;
                    } else {
                        StagedTurn::append_delta(&mut self.transcript, &text);
                    }
                }
                Event::Audio { pcm, item } => {
                    if !self.capabilities.audio_output || !self.eligible() {
                        continue;
                    }
                    self.playback.audio(item, pcm.len());
                    self.revoke();
                    self.interrupted = false;
                    self.awaiting_turn = true;
                    self.echo.speaker(&pcm);
                    match destination {
                        Destination::Brain(events) => {
                            self.speaking = true;
                            events.emit(BrainEvent::Audio(pcm)).await?;
                        }
                        Destination::Speech(events) => {
                            self.finish_utterance(events).await?;
                            events.emit(SpeechEvent::Audio(pcm)).await?;
                        }
                    }
                }
                Event::Text(text) => {
                    if let Destination::Brain(events) = destination
                        && self.eligible()
                    {
                        self.revoke();
                        self.interrupted = false;
                        self.awaiting_turn = true;
                        self.speaking = true;
                        StagedTurn::append_delta(&mut self.answer, &text);
                        events.emit(BrainEvent::TextDelta(text)).await?;
                    }
                }
                Event::Calls(calls) => {
                    if self
                        .snapshot()
                        .is_some_and(|state| state.deadline.is_none())
                    {
                        // There is no Turn to own the call, even on a warm socket.
                        return Ok(None);
                    }
                    if let Destination::Brain(events) = destination
                        && !self.interrupted
                        && self.eligible()
                    {
                        self.revoke();
                        self.awaiting_turn = true;
                        self.tool_calls(ctx, events, connection, calls).await?;
                    }
                }
                Event::Withdraw(ids) => {
                    if let Destination::Brain(events) = destination {
                        for id in ids {
                            if self.visual.as_ref().is_some_and(|w| w.command_id == id) {
                                self.visual = None;
                                connection.after_screen = None;
                            }
                            let queued = self.deferred_tools.len();
                            self.deferred_tools.retain(|(cid, _)| cid != &id);
                            let pending = self.pending.remove(&id);
                            if pending.is_some() || self.deferred_tools.len() != queued {
                                self.turn_withdrawn = true;
                                self.staged.abort();
                            }
                            if let Some((_, authority)) = pending {
                                invalidated |= authority.turn_id == self.turns_ended + 1;
                                events
                                    .emit(BrainEvent::ToolWithdrawn {
                                        command_id: id,
                                        turn_id: authority.turn_id,
                                    })
                                    .await?;
                            }
                        }
                        if self.done_while_pending && self.pending.is_empty() {
                            self.finish_turn(ctx, events).await?;
                        }
                    }
                }
                Event::Done { id, usage, status } => {
                    if !self.retire(
                        connection,
                        id,
                        &usage,
                        matches!(status, Completion::Cancelled),
                    ) {
                        continue;
                    }
                    self.revoke();
                    if let Destination::Speech(events) = destination {
                        self.awaiting_turn = false;
                        self.finish_utterance(events).await?;
                        continue;
                    }
                    let Destination::Brain(events) = destination else {
                        unreachable!()
                    };
                    if let Completion::Tools(calls) = status {
                        // The response carrying a call may end before or after its
                        // result. Never finish the follow-up on this terminal.
                        self.awaiting_turn = true;
                        if !calls.is_empty() {
                            self.tool_calls(ctx, events, connection, calls).await?;
                        }
                        continue;
                    }
                    self.speaking = false;
                    // Gemini Live can end the tool request before receiving its result.
                    if matches!(status, Completion::Completed)
                        && (!self.pending.is_empty() || self.visual.is_some())
                        && can_answer
                    {
                        self.awaiting_turn = true;
                        self.audio_pending = false;
                        self.done_while_pending = true;
                        continue;
                    }
                    self.awaiting_turn = false;
                    if std::mem::take(&mut self.interrupted) {
                        continue;
                    }
                    if matches!(status, Completion::Failed) {
                        return Err(ModelError::Protocol(
                            "Realtime response did not complete".into(),
                        ));
                    }
                    self.audio_pending = false;
                    if matches!(status, Completion::Cancelled) {
                        self.interrupt(events, async { Ok(()) }).await?;
                        self.interrupted = false;
                        invalidated = true;
                    } else {
                        self.finish_turn(ctx, events).await?;
                    }
                }
            }
        }
        if invalidated {
            connection.after_screen = None;
            self.revoke();
            self.invalidate();
            // Barge-in keeps this socket. Erase a visible cue without crediting
            // the retired observation to the next turn.
            if let Some((_, _, clean)) = self.marked_source.take() {
                let data = media::realtime_jpeg(clean, connection.vision_max_edge).await?;
                connection.dispatch(ctx, Outbound::Image(data)).await?;
                self.uploaded();
            }
        }
        Ok(Some(invalidated))
    }
    fn invalidate(&mut self) {
        self.visual = None;
        self.pacer.cancel();
        self.baseline = None;
        self.digest = None;
        self.encoding.clear();
        self.pointing.clear();
        self.clean_source = None;
        self.latest = None;
        self.scene = tools::Scene::default();
        self.gate = FrameGate::default();
    }

    pub(super) async fn interrupt(
        &mut self,
        events: &Events<BrainEvent>,
        upstream: impl Future<Output = Result<(), ModelError>>,
    ) -> Result<(), ModelError> {
        if let Some(binding) = self.active.clone() {
            let mut empty = None;
            let pending = self
                .visual
                .as_mut()
                .map_or(&mut empty, |wait| &mut wait.pending);
            binding.retire(&mut self.active, pending);
        }
        self.invalidate();
        self.playback = Playback::default();
        self.interrupted = true;
        self.turn_withdrawn = false;
        self.staged.abort();
        self.transcript.clear();
        self.answer.clear();
        self.pending.clear();
        self.deferred_tools.clear();

        self.turns_ended += 1;
        self.malformed_calls = 0;
        events.emit(BrainEvent::Interrupted).await?;
        // The producer runs in the output stream. Yield so Owner can consume
        // the interruption even if the following provider write never flushes.
        tokio::task::yield_now().await;
        upstream.await
    }

    async fn tool_calls(
        &mut self,
        ctx: &Ctx,
        events: &Events<BrainEvent>,
        connection: &mut Connection,
        calls: Vec<ToolCall>,
    ) -> Result<(), ModelError> {
        if !self.eligible() || self.interrupted {
            return Ok(());
        }
        if !self.capabilities.tools {
            return Err(ModelError::Protocol(
                "Structured tools unavailable for this session".into(),
            ));
        }
        // A realtime call may be repeated in the terminal response. Gemini
        // addresses independent batches and may reuse a completed id.
        let mut ids = HashSet::new();
        let mut batch = Vec::with_capacity(calls.len());
        for ToolCall { id, name, args } in calls {
            if id.trim().is_empty() || name.trim().is_empty() {
                return Err(ModelError::Protocol(
                    "Live tool call requires a nonempty string id and name".into(),
                ));
            }
            if self.seen_calls.contains(&id) {
                continue;
            }
            if self.pending.contains_key(&id) || !ids.insert(id.clone()) {
                return Err(ModelError::Protocol("Duplicate Live tool call id".into()));
            }
            let tool = if name == "observe" { "inspect" } else { &name };
            let update =
                if !history::tool_allowed(tool, ctx.execution_mode, self.blocks, self.still) {
                    Err(ModelError::Protocol(
                        "The current execution mode or profile does not permit this tool".into(),
                    )
                    .into())
                } else {
                    args.map_err(tools::ToolError::from)
                        .and_then(|args| tools::checked(self.motor, tool, args, false))
                        .map(|(update, _)| update)
                };
            batch.push((id, name, update));
        }
        if batch.is_empty() {
            return Ok(());
        }
        // Validate every sibling before reserving ids or advancing the scene.
        if batch.iter().any(|(_, _, update)| update.is_err()) {
            self.malformed_calls += 1;
            if self.malformed_calls > RETRY_LIMIT {
                return Err(ModelError::Protocol(format!(
                    "{} consecutive malformed desktop tool calls",
                    self.malformed_calls
                )));
            }
            let items = batch
                .iter()
                .map(|(id, name, update)| Answer {
                    id,
                    name,
                    output: tools::feedback(update),
                    correction: true,
                })
                .collect();
            connection
                .dispatch(
                    ctx,
                    Outbound::Answers {
                        items,
                        complete: true,
                    },
                )
                .await?;
            self.usage.record_retry();
            return Ok(());
        }

        // Do not let a queued motion overtake the owner's transition to a
        // review or action. Its explicit clean replacement is still eligible.
        self.clean_source = None;
        self.malformed_calls = 0;
        for (id, name, update) in batch {
            if !self.eligible()
                || self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.origin.session_id != ctx.session_id)
            {
                break;
            }
            let authority = TurnAuthority {
                turn_id: self.turns_ended + 1,
                generation_id: self
                    .active
                    .as_ref()
                    .map_or(ctx.generation_id, |a| a.origin.generation_id),
                ..TurnAuthority::first(ctx)
            };
            self.pending.insert(id.clone(), (name, authority));
            if self.audio_policy != AudioPolicy::Continuous {
                Self::remember_id(&mut self.seen_calls, id.clone());
            }
            let mut event = self.scene.event(
                ctx,
                &mut self.seq,
                id,
                update.map_err(|failure| failure.error)?,
            );
            // Keep the validated response generation even without a new frame.
            // Owner can then Nack tools that cannot recover the scene.
            if let Some(binding) = &self.active
                && let BrainEvent::Update { envelope, .. } = &mut event
            {
                envelope.generation_id = binding.origin.generation_id;
            }
            events.emit(event).await?;
        }
        Ok(())
    }
    // A reply can start playing well before turnComplete. Commit the previous
    // utterance before playback so a genuine interruption starts a fresh one.
    async fn finish_utterance(&mut self, events: &Events<SpeechEvent>) -> Result<(), ModelError> {
        if self.speaking {
            if !self.transcript.is_empty() {
                events
                    .emit(SpeechEvent::Final(std::mem::take(&mut self.transcript)))
                    .await?;
            }
            self.speaking = false;
            events.emit(SpeechEvent::SpeechEnded).await?;
        }
        Ok(())
    }
}
