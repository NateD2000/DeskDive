//! Owner transitions, execution authority and completed-turn records.
use super::*;
use crate::telemetry::history::{
    HistoryAction, HistoryDescriptor, HistoryPoint, HistoryStep, HistoryVersion,
};

pub(super) struct Turn {
    pub(super) still_requested: bool,
    started: Instant,
    generation_id: u64,
    steps: Vec<HistoryStep>,
}

impl Owner {
    pub(super) fn proposal_origin(&self) -> ProposalOrigin {
        ProposalOrigin {
            session_id: self.status.session_id.clone(),
            epoch: self.authority.epoch(),
            generation_id: self.status.generation_id,
            turn_id: self.turn_id + u64::from(self.turn.is_none()),
        }
    }

    pub(super) fn permits(&self, origin: &ProposalOrigin) -> bool {
        self.authority.permits(origin)
            && origin.session_id == self.status.session_id
            && origin.generation_id == self.status.generation_id
    }

    pub(super) fn intervention_available(&self) -> bool {
        let caps = self.desktop.capabilities();
        caps.physical_input_monitoring && caps.intervention.is_some()
    }

    pub(super) fn require_monitor(&self) -> Result<(), ControlError> {
        let acting = self.config.execution_mode <= ExecutionMode::StepConfirm
            && self.desktop.capabilities().input_injection;
        if self.monitor != MonitorState::Healthy || (acting && !self.intervention_available()) {
            return Err(
                DesktopError::Unavailable("Physical input monitor unavailable".into()).into(),
            );
        }
        Ok(())
    }

    pub(super) fn target_capture(&self, reply: &Destination) -> CaptureRequest {
        let mut request = self.config.capture.clone();
        if reply.caller.is_some()
            && let Some(frame) = &self.client_observation
            && !frame.monitors.is_empty()
        {
            request.monitor_id = frame
                .monitors
                .iter()
                .find(|m| m.bounds == frame.bounds)
                .map(|m| m.id.clone());
        }
        request
    }

    pub(super) async fn settle_turn(&mut self) {
        let was_running = self.status.state == Running;
        if was_running {
            if self.speech.is_some() {
                self.status.state = Listening;
            } else {
                self.status.state = Ready;
                self.listen();
            }
        }
        self.finish_command();
        if was_running
            && let Err(error) = self
                .overlay
                .finish_hud(self.scene(), self.hud_context())
                .await
        {
            self.report_error(error);
        }
    }

    pub(super) async fn reset_session(
        &mut self,
        reason: SessionResetReason,
    ) -> Result<SessionResetOutcome, ControlError> {
        if self.pending.is_some() {
            return Ok(SessionResetOutcome::ReviewActive);
        }
        if matches!(
            self.overlay.active_trusted(),
            Some(crate::overlay::TrustedPresentation::AgentPermission { .. })
        ) {
            return Ok(SessionResetOutcome::AgentPermissionActive);
        }
        let caps = self.desktop.capabilities();
        let next_state = match self.status.state {
            Paused | Terminated | Editing => self.status.state,
            _ if self.monitor == MonitorState::Failed && caps.capture && !caps.input_injection => {
                Ready
            }
            _ if self.monitor != MonitorState::Healthy => Paused,
            _ => Ready,
        };
        let takeover = self.takeover_until;
        let drained = self.interrupt(next_state).await;
        self.takeover_until = takeover;
        drained?;
        self.spending_limit_reached();
        self.review_ctrl = false;
        self.progress = gate::ProgressGuard::default();
        self.command_acted = false;
        self.models
            .brain
            .retire_session(&self.status.session_id)
            .await;
        self.status.session_id = Uuid::new_v4().to_string();
        self.status.pause_cause = None;
        self.client_observation = None;
        self.capture_request = self.config.capture.clone();
        if next_state == Ready {
            self.listen();
        }
        Ok(SessionResetOutcome::Reset {
            session_id: self.status.session_id.clone(),
            reason,
        })
    }

    pub(super) async fn begin_edit(&mut self) -> Result<(), ControlError> {
        self.require_monitor()?;
        if matches!(self.status.state, Terminated | Paused) {
            return Err(ControlError::Blocked(self.status.state));
        }
        self.interrupt(Editing).await
    }

    pub(super) async fn resume(&mut self) -> Result<(), ControlError> {
        self.require_monitor()?;
        if self.status.state == Reviewing {
            return Err(ControlError::Blocked(Reviewing));
        }
        if matches!(self.status.state, Terminated | Paused | Editing) {
            self.authority.reactivate();
            self.progress = gate::ProgressGuard::default();
            self.status.state = Ready;
            self.status.pause_cause = None;
            self.listen();
            self.present().await?;
        }
        Ok(())
    }

    pub(super) async fn apply_execution_mode(
        &mut self,
        mode: ExecutionMode,
    ) -> Result<(), ControlError> {
        let stricter = mode.is_stricter_than(self.config.execution_mode);
        self.config.execution_mode = mode;
        if stricter && matches!(self.status.state, Running | Reviewing) {
            self.interrupt(Paused).await
        } else {
            if self.dialogue.as_ref().is_some_and(|brain| brain.dormant) {
                self.dialogue = None;
            }
            Ok(())
        }
    }

    pub(super) async fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            self.partial(String::new());
            self.speech = None;
            if self.status.state == Listening {
                self.status.state = Ready;
                if let Err(error) = self.present().await {
                    self.report_error(error);
                }
            }
        } else if self.status.state == Ready {
            self.listen();
            if self.status.state == Listening
                && let Err(error) = self.present().await
            {
                self.report_error(error);
            }
        }
    }

    pub(super) fn clear_playback(&mut self) {
        self.playback = None;
        self.playing_turn = None;
    }

    pub(super) fn cancel_work(&mut self) {
        self.retire_pointing();
        if matches!(
            self.still_notice,
            Some((StillExportNotice::Saving | StillExportNotice::Reviewing, _))
        ) {
            self.still_notice = None;
        }
        self.input_use = InputUse::Free;
        self.active_command = None;
        self.review_observation = None;
        std::mem::take(&mut self.token).cancel();
    }

    pub(super) fn clear_turn(&mut self) {
        self.partial(String::new());
        self.repeats.reset();
        self.plan = None;
        self.progress = gate::ProgressGuard::default();
        self.cancel_work();
        self.audio_queue.clear();
        self.clear_playback();
        self.hud_command = None;
        self.instant_turn = false;
        self.takeover_until = None;
        self.status.generation_id += 1;
    }

    pub(super) fn retire_generation(&mut self) {
        self.clear_turn();
        self.dialogue = None;
        self.speech = None;
    }

    pub(super) fn report_error(&self, error: impl std::fmt::Display) {
        let _ = self.events.send(SessionEvent::Error(error.to_string()));
    }

    pub(super) async fn pause_with_error(&mut self, error: impl std::fmt::Display) {
        self.report_error(error);
        self.record_outcome(CommandOutcome::Failed);
        let _ = self.interrupt(Paused).await;
    }

    pub(super) async fn pause_for(&mut self, cause: PauseCause) -> Result<(), ControlError> {
        self.status.pause_cause = Some(cause);
        self.interrupt(Paused).await
    }

    pub(super) async fn interrupt(&mut self, state: SessionState) -> Result<(), ControlError> {
        let cause = if blocked(state) {
            ControlError::Blocked(state)
        } else {
            ModelError::Cancelled.into()
        };
        self.interrupt_with(state, cause).await
    }

    pub(super) fn status_snapshot(&mut self) -> ControlStatus {
        self.status.execution_epoch = self.authority.epoch();
        self.status.grant_owner = self.authority.owner(Instant::now().into());
        self.status.clone()
    }

    // The destination state alone cannot distinguish an explicit model
    // cancellation from a blocked desktop or a failed transport.
    pub(super) async fn interrupt_with(
        &mut self,
        state: SessionState,
        cause: ControlError,
    ) -> Result<(), ControlError> {
        if matches!(state, Paused | Terminated | Editing) {
            self.authority.revoke();
            self.voice_grant = None;
        }
        let leaving_running = self.status.state == Running && state == Listening;
        self.overlay.invalidate_feedback(self.status.generation_id);
        self.retire_generation();
        self.status.scene_revision += 1;
        self.status.state = state;
        if state != Paused {
            self.status.pause_cause = None;
        }
        self.status.review_id = None;
        self.still_notice = None;
        if let Some(pending) = &self.pending {
            // Cancelled, timed out or interrupted: any end other than a Confirm.
            crate::audit::record(
                "approval_not_given",
                serde_json::json!({"session": self.status.session_id,
                    "review": pending.prompt.review_id}),
            );
            if let Some(lease) = pending.grant {
                self.authority.release(lease.id);
            }
            if pending.pin.is_some() {
                self.block = None;
            }
        }
        self.pending = None;
        // Dropping it withdraws the request from the phone.
        self.phone_wait = None;
        self.status.observation_id = None;
        self.last = None;
        self.client_observation = None;
        self.annotations = None;
        let drained = self.drain_cancelled(true, cause).await;
        self.record_outcome(if state == Terminated {
            CommandOutcome::Stopped
        } else {
            CommandOutcome::Cancelled
        });
        if drained.is_err() && state != Terminated {
            if self.authority.is_active() {
                self.authority.revoke();
            }
            self.status.state = Paused;
        }
        self.finish_command();
        // A replacement command draws Running in its cancellable capture job.
        if self.status.state != Running {
            self.present()
                .await
                .inspect_err(|error| self.report_error(error))?;
        }
        if leaving_running {
            self.takeover_until = Some(Instant::now());
        }
        drained
    }

    pub(super) async fn drain_cancelled(
        &mut self,
        flush_playback: bool,
        interrupted: ControlError,
    ) -> Result<(), ControlError> {
        // Poll cancellation while releasing. An in-flight apply may still hold
        // the backend lock that release_all_inputs needs. A hidden HUD also
        // needs its paired restore before we present the new state.
        let job = self.job.take();
        let (drained, released, flushed) = tokio::join!(
            async move {
                match job {
                    Some(job) => Some(job.await),
                    None => None,
                }
            },
            self.desktop.release_all_inputs(),
            async {
                if flush_playback && let Some(audio) = &self.audio {
                    audio.flush_playback().await?;
                }
                Ok::<_, AudioError>(())
            }
        );
        if let Some((work, completion)) = drained {
            self.record_work(&work);
            // Withdrawal suppresses the tool response, not the grant holder's outcome.
            if !matches!(completion, Completion::Observed(..)) {
                self.record_outcome(match interrupted {
                    ControlError::Blocked(Terminated) => CommandOutcome::Stopped,
                    ControlError::Model(ModelError::Cancelled) => CommandOutcome::Cancelled,
                    _ => CommandOutcome::Failed,
                });
            }
            match completion {
                Completion::Submitted(
                    mut reply,
                    approval,
                    _,
                    Ok(
                        message @ (ResultMsg::AppliedUnverified { .. }
                        | ResultMsg::Executed { .. }
                        | ResultMsg::Verified(_)),
                    ),
                ) => {
                    // The input already landed. Keep its receipt for the local
                    // caller or reviewer, but do not answer a withdrawn tool.
                    let unverified = |receipt| ResultMsg::AppliedUnverified {
                        receipt,
                        reason: format!("Action executed. Verification interrupted: {interrupted}"),
                    };
                    let message = match message {
                        ResultMsg::Executed { receipt, .. } => unverified(receipt),
                        ResultMsg::Verified(evidence) => {
                            // Verified carries the observation and elapsed time used by Host.
                            let completed_at = Instant::now();
                            unverified(Receipt {
                                observation_id: evidence.observation_id,
                                started_at: completed_at - evidence.elapsed,
                                completed_at,
                            })
                        }
                        message => message,
                    };
                    self.record_outcome(CommandOutcome::AppliedUnverified);
                    self.last = None;
                    self.client_observation = None;
                    self.status.observation_id = None;
                    reply.tool = None;
                    self.finish_step(reply, approval, Ok(message));
                }
                Completion::Admitted(mut reply, _, _)
                | Completion::Proposed(mut reply, _)
                | Completion::Submitted(mut reply, None, ..)
                | Completion::Annotated(mut reply, _, _) => {
                    // A withdrawn call must never receive tool feedback.
                    reply.tool = None;
                    self.finish_step(reply, None, Err(interrupted));
                }
                Completion::Rechecked(approval, _) => {
                    self.finish_review(approval, None, Err(interrupted));
                }
                Completion::Submitted(mut reply, Some(approval), ..) => {
                    reply.tool = None;
                    self.finish_review(approval, Some(reply), Err(interrupted));
                }
                Completion::Prompt(_, reply, _) => {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(interrupted));
                    }
                }
                Completion::Observed(reply, _) => {
                    let _ = reply.send(Err(interrupted));
                }
            }
        }
        if let Err(error) = &released {
            self.record_outcome(CommandOutcome::Failed);
            self.report_error(error);
        }
        if let Err(error) = &flushed {
            self.record_outcome(CommandOutcome::Failed);
            self.report_error(error);
        }
        released?;
        flushed?;
        Ok(())
    }

    // Successful stream completion cannot upgrade a failed or unverified action.
    pub(super) fn record_outcome(&mut self, outcome: CommandOutcome) {
        fn merge(current: &mut CommandOutcome, outcome: CommandOutcome) {
            match (*current, outcome) {
                (CommandOutcome::AppliedUnverified, _) => {}
                (_, CommandOutcome::AppliedUnverified) => *current = outcome,
                (CommandOutcome::Stopped, _) => {}
                (_, CommandOutcome::Stopped) => *current = outcome,
                (CommandOutcome::Failed, _) => {}
                (_, CommandOutcome::Completed) => {}
                _ => *current = outcome,
            }
        }
        merge(&mut self.turn_outcome, outcome);
        if let Some((_, current)) = &mut self.terminal {
            merge(current, outcome);
        }
    }

    pub(super) fn begin_turn(&mut self) {
        if self.turn.is_none() {
            self.still_notice = None;
            self.turn = Some(Turn {
                still_requested: false,
                started: Instant::now(),
                generation_id: self.status.generation_id,
                steps: Vec::new(),
            });
            self.dry_run_steps.clear();
            self.active_step = None;
            self.plan = None;
            self.turn_id += 1;
            // Fork: each new command starts back on the default brain model.
            crate::escalation::set(None);
            self.turn_outcome = CommandOutcome::Completed;
            self.verify_budget = work::VerifyBudget::default();
        }
    }

    pub(super) fn acquire_voice_grant(&mut self) -> Result<(), ControlError> {
        if self.voice_grant.is_none() {
            self.voice_grant = Some(
                self.authority
                    .acquire(GrantOwner::Voice, None, Instant::now().into())
                    .map_err(ControlError::Busy)?,
            );
        }
        Ok(())
    }

    pub(super) fn release_voice_grant(&mut self) {
        if let Some(lease) = self.voice_grant.take() {
            self.authority.release(lease.id);
        }
    }

    fn usage_delta(&mut self) -> crate::models::brain::Usage {
        let current = self.models.brain.usage();
        let prev = self.last_usage;
        self.last_usage = current;
        if current.input_tokens < prev.input_tokens || current.output_tokens < prev.output_tokens {
            current
        } else {
            crate::models::brain::Usage {
                input_tokens: current.input_tokens - prev.input_tokens,
                text_input_tokens: current
                    .text_input_tokens
                    .saturating_sub(prev.text_input_tokens),
                image_input_tokens: current
                    .image_input_tokens
                    .saturating_sub(prev.image_input_tokens),
                audio_input_tokens: current
                    .audio_input_tokens
                    .saturating_sub(prev.audio_input_tokens),
                cached_input_tokens: current
                    .cached_input_tokens
                    .saturating_sub(prev.cached_input_tokens),
                cached_text_input_tokens: current
                    .cached_text_input_tokens
                    .saturating_sub(prev.cached_text_input_tokens),
                cached_image_input_tokens: current
                    .cached_image_input_tokens
                    .saturating_sub(prev.cached_image_input_tokens),
                cached_audio_input_tokens: current
                    .cached_audio_input_tokens
                    .saturating_sub(prev.cached_audio_input_tokens),
                output_tokens: current.output_tokens - prev.output_tokens,
                text_output_tokens: current
                    .text_output_tokens
                    .saturating_sub(prev.text_output_tokens),
                audio_output_tokens: current
                    .audio_output_tokens
                    .saturating_sub(prev.audio_output_tokens),
                retries: current.retries.saturating_sub(prev.retries),
                images_sent: current.images_sent.saturating_sub(prev.images_sent),
                frames_skipped: current.frames_skipped.saturating_sub(prev.frames_skipped),
                rotations: current.rotations.saturating_sub(prev.rotations),
            }
        }
    }

    /// Starts the first request; the others wait until it ends well.
    pub(super) async fn run_queue(&mut self, mut items: std::collections::VecDeque<String>) {
        let Some(first) = items.pop_front() else {
            return;
        };
        // A new command empties the queue, so the rest goes back after it.
        self.command(CommandOrigin::LocalText, first, None).await;
        if self.command_origin.is_some() {
            self.queue = items;
        } else {
            self.report_error("The queue stopped: a request could not start");
        }
    }

    pub(super) fn drop_queue(&mut self) {
        let left = std::mem::take(&mut self.queue).len();
        if left > 0 {
            let say = format!("The queue stopped. Not started: {left}.");
            let _ = self.events.send(SessionEvent::Text(say));
        }
    }

    pub(super) fn finish_command(&mut self) {
        self.release_voice_grant();
        let turn = self.turn.take();
        let numbers = turn.as_ref().map(|turn| {
            let seconds = turn.started.elapsed().as_secs();
            (seconds, crate::control::report::count(&turn.steps))
        });
        self.dry_run_steps.clear();
        self.active_step = None;
        let delta = self.usage_delta();
        let bytes_avoided = std::mem::take(&mut self.bytes_avoided);
        let decider_calls_saved = std::mem::take(&mut self.decider_calls_saved);
        let has_usage = delta != crate::models::brain::Usage::default()
            || bytes_avoided != 0
            || decider_calls_saved != 0;
        if (turn.is_some() || has_usage)
            && let Some((sink, provider, model)) = self.runtime.telemetry.clone()
        {
            let timestamp_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let session_id =
                Uuid::parse_str(&self.status.session_id).expect("owner-generated session UUID");
            let turn_id = self.turn_id;
            let state = self.status.state;
            let finished = Instant::now();
            tokio::task::spawn_blocking(move || {
                if has_usage {
                    let record = crate::telemetry::UsageRecord::from_brain_usage(
                        timestamp_ms,
                        "brain",
                        provider,
                        model,
                        delta,
                        bytes_avoided,
                        decider_calls_saved,
                    );
                    if let Err(error) = sink.record(crate::telemetry::TelemetryEvent::Usage(record))
                    {
                        tracing::warn!(%error, "Failed to record usage telemetry");
                    }
                }
                if let Some(turn) = turn {
                    let record = crate::telemetry::HistoryRecord {
                        timestamp_ms,
                        session_id,
                        generation_id: turn.generation_id,
                        turn_id,
                        state,
                        elapsed_ms: finished.duration_since(turn.started).as_millis() as u64,
                        steps: crate::telemetry::history::HistorySteps::try_from(turn.steps)
                            .expect("monotonic owner history"),
                    };
                    if let Err(error) =
                        sink.record(crate::telemetry::TelemetryEvent::History(record))
                    {
                        tracing::warn!(%error, "Failed to record history telemetry");
                    }
                }
            });
        }
        let had_command = self.command_origin.take().is_some();
        let outcome = std::mem::replace(&mut self.turn_outcome, CommandOutcome::Completed);
        if let Some(request) = self.report_command.take()
            && let Some((seconds, counts)) = numbers
        {
            crate::control::report::save(&request, outcome, seconds, counts);
        }
        // Most apps can't prove that a click worked, so unverified may go on.
        if !matches!(
            outcome,
            CommandOutcome::Completed | CommandOutcome::AppliedUnverified
        ) {
            self.drop_queue();
        }
        let steps = std::mem::take(&mut self.experience_steps);
        if let Some(command) = self.experience_command.take()
            && outcome == CommandOutcome::Completed
        {
            crate::control::experience::save(&command, steps);
        }
        if let Some((reply, outcome)) = self.terminal.take() {
            self.overlay.set_companion_outcome(outcome);
            let _ = reply.send(Ok(outcome));
        } else if had_command {
            self.overlay.set_companion_outcome(outcome);
        }
    }

    pub(super) fn record_work(&mut self, work: &Work) {
        // Still exports bypass Completion::Admitted. Keep the ID the Brain
        // can use to cancel before review replaces the last observation.
        if let Some(pending) = &self.pending
            && pending.pin.is_none()
            && matches!(pending.update, Update::StillExport)
        {
            self.review_observation = self.dialogue.as_ref().and_then(|brain| {
                brain
                    .frames
                    .visible_id(self.status.observation_id?, self.status.scene_revision)
            });
        }
        self.decider_calls_saved += work.decider_calls_saved;
        if let Some(step) = &mut self.active_step
            && work.location.is_some()
        {
            step.location = work.location;
        }
        if self.config.step_timeline
            && let Some(step) = &mut self.active_step
        {
            step.after = work.last.as_ref().map(|obs| obs.frame.clone());
        }
    }

    fn push_history_step(
        &mut self,
        step: Step,
        dry_run: bool,
        result: &Result<ResultMsg, ControlError>,
    ) {
        let disposition = step_disposition(result);
        use crate::telemetry::history::HistoryDisposition as D;
        if !dry_run
            && matches!(
                disposition,
                D::Executed | D::Verified | D::AppliedUnverified
            )
            && let Some(name) = &step.name
        {
            crate::control::undo::screen_done(name);
        }
        if !dry_run
            && matches!(
                disposition,
                crate::telemetry::history::HistoryDisposition::Executed
                    | crate::telemetry::history::HistoryDisposition::Verified
            )
            && let Some(name) = step.name.clone()
        {
            self.experience_steps.push(name);
        }
        let turn = self.turn.as_mut().expect("step belongs to an active turn");
        let offset_ms = turn.started.elapsed().as_millis() as u64;
        if step.before.is_some() || step.after.is_some() {
            crate::telemetry::timeline::save_frames(
                &self.status.session_id,
                self.turn_id,
                turn.steps.len(),
                step.before.clone(),
                step.after.clone(),
            );
        }
        let (display_ref, descriptor) = step
            .location
            .map_or((0, HistoryDescriptor::NonSpatial), |p| {
                (p.display_ref, p.descriptor)
            });
        crate::audit::record(
            "action",
            serde_json::json!({"session": self.status.session_id, "turn": self.turn_id,
                "action": step.action, "target": descriptor, "result": disposition,
                "confirmed": step.confirmed, "dry_run": dry_run}),
        );
        turn.steps.push(HistoryStep {
            version: HistoryVersion::V1,
            action: step.action,
            descriptor,
            display_ref,
            offset_ms,
            disposition,
            confirmed: step.confirmed,
            dry_run,
        });
        let failures = turn
            .steps
            .iter()
            .filter(|s| {
                use crate::telemetry::history::HistoryDisposition as D;
                matches!(s.disposition, D::Failed | D::Blocked)
            })
            .count();
        self.escalate_if(crate::escalation::should_escalate(failures, false));
    }

    /// Fork: move the rest of this task to the configured stronger model.
    pub(super) fn escalate_if(&self, due: bool) {
        if due
            && crate::escalation::model().is_none()
            && let Some(model) = &self.config.escalate_model
        {
            crate::escalation::set(Some(model.clone()));
        }
    }

    pub(super) fn finalize_active_step(&mut self, result: &Result<ResultMsg, ControlError>) {
        if let Some(step) = self.active_step.take() {
            self.push_history_step(step, false, result);
        }
    }

    pub(super) fn turnover_brief(&self) -> Option<String> {
        let steps = self.turn.as_ref().map_or(&[][..], |turn| &turn.steps[..]);
        turnover(
            steps,
            self.active_step.is_some(),
            self.status.state == Reviewing,
        )
    }

    pub(super) fn flush_dry_run_steps(&mut self, result: &Result<ResultMsg, ControlError>) {
        for step in std::mem::take(&mut self.dry_run_steps) {
            self.push_history_step(step, true, result);
        }
    }
}

/// Fork: "Spent $0.42 of $2.00" for the panel's route line.
pub(super) fn spend_label(known_micro_usd: u64, unknown: bool, limit: Option<u64>) -> String {
    let usd = |micro: u64| format!("${:.2}", micro as f64 / 1_000_000.0);
    let mut label = format!("Spent {}", usd(known_micro_usd));
    if let Some(limit) = limit {
        label.push_str(&format!(" of {}", usd(limit)));
    }
    if unknown {
        label.push_str(" + unpriced");
    }
    label
}

/// Fork: a spoken watch turnover from step metadata only, never screen text.
fn turnover(steps: &[HistoryStep], in_progress: bool, reviewing: bool) -> Option<String> {
    use crate::telemetry::history::HistoryDisposition as D;
    if steps.is_empty() && !in_progress && !reviewing {
        return None;
    }
    let count = |want: &[D]| {
        steps
            .iter()
            .filter(|s| !s.dry_run && want.contains(&s.disposition))
            .count()
    };
    let plural = |n: usize| if n == 1 { "step" } else { "steps" };
    let done = count(&[D::Executed, D::Verified, D::AppliedUnverified]);
    let unchecked = count(&[D::AppliedUnverified]);
    let failed = count(&[D::Failed, D::Blocked]);
    let mut brief = String::from("\nYou have control. ");
    match (done, unchecked) {
        (0, _) => brief.push_str("No steps finished yet. "),
        (n, 0) => brief.push_str(&format!("Done: {n} {}. ", plural(n))),
        (n, u) => brief.push_str(&format!("Done: {n} {}, {u} not checked. ", plural(n))),
    }
    if failed > 0 {
        brief.push_str(&format!("{failed} {} failed. ", plural(failed)));
    }
    if in_progress {
        brief.push_str("One step was in progress, so check it landed. ");
    }
    if reviewing {
        brief.push_str("A step was waiting for your confirmation and was cancelled. ");
    }
    brief.push_str("The rest of the task is on hold until you resume.");
    Some(brief)
}

pub(super) struct Step {
    action: HistoryAction,
    pub location: Option<Location>,
    confirmed: bool,
    /// Fork: frames for the step timeline, kept only when it is on.
    pub before: Option<Arc<image::RgbaImage>>,
    after: Option<Arc<image::RgbaImage>>,
    /// Fork (B4): how the step reads in a remembered request.
    pub name: Option<String>,
}

impl Step {
    pub(super) fn new(update: &Update, confirmed: bool) -> Option<Self> {
        use HistoryAction as A;
        let action = match update {
            Update::Ready(Action::Move { .. }) => A::Move,
            Update::Ready(Action::Click { .. }) => A::Click,
            Update::Ready(Action::Drag { .. }) => A::Drag,
            Update::Ready(Action::Scroll { .. }) => A::Scroll,
            Update::Ready(Action::Key { .. }) => A::Key,
            Update::Ready(Action::Text(_)) => A::Text,
            Update::Ready(Action::Wait(_)) => A::Wait,
            Update::Ready(Action::Inspect { .. }) => A::Inspect,
            _ if crate::control::success::target(update).is_some() => A::Inspect,
            _ if crate::control::handoff::target(update).is_some() => A::File,
            Update::SemanticAction { intent, .. }
                if crate::control::files::label(intent).is_some() =>
            {
                A::File
            }
            Update::SemanticAction { intent, .. } => match intent.to_ascii_lowercase().as_str() {
                "open_url" | "launch_app" => A::Launch,
                "focus_window" => A::Focus,
                "clipboard_paste" => A::Text,
                name if name == "click" || gate::destructive(name) => A::Click,
                _ => return None,
            },
            _ => return None,
        };
        Some(Self {
            action,
            location: None,
            confirmed,
            before: None,
            after: None,
            name: (crate::control::experience::enabled() || crate::control::undo::enabled())
                .then(|| crate::control::experience::name(update))
                .flatten(),
        })
    }
}

#[derive(Clone, Copy)]
pub(in crate::control) struct Location {
    display_ref: u32,
    descriptor: HistoryDescriptor,
}

impl Location {
    pub(in crate::control) fn new(
        frame: &Observation,
        from: Option<(i32, i32)>,
        to: (i32, i32),
    ) -> Result<Self, DesktopError> {
        let mut displays: Vec<_> = frame.monitors.iter().collect();
        displays.sort_by_key(|m| (m.bounds.x, m.bounds.y, &m.id));
        let display = |(x, y)| {
            if frame.bounds.contains(x, y) {
                if displays.is_empty() {
                    return Ok((0, frame.bounds));
                }
                if let Some((index, monitor)) = displays
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.bounds.contains(x, y))
                {
                    return Ok((index as u32, monitor.bounds));
                }
            }
            Err(DesktopError::InvalidInput(
                "Target outside active displays".into(),
            ))
        };
        let (display_ref, bounds) = display(to)?;
        let point = |bounds, (x, y)| {
            let p = NormPoint::from_pixel(bounds, x, y)?;
            HistoryPoint::try_from([p.x, p.y]).map_err(|e| DesktopError::InvalidInput(e.into()))
        };
        // V1 has one display index. Points are display-local, while both
        // endpoints of a drag use the desktop union, including cross-display drags.
        let descriptor = if let Some(from) = from {
            display(from)?;
            let union = if frame.monitors.is_empty() {
                frame.bounds
            } else {
                crate::desktop::CoordinateMapper::new(frame.monitors.clone())?.bounds(None)?
            };
            HistoryDescriptor::Vector {
                from: point(union, from)?,
                to: point(union, to)?,
            }
        } else {
            HistoryDescriptor::Point(point(bounds, to)?)
        };
        Ok(Self {
            display_ref,
            descriptor,
        })
    }
}

pub(super) fn step_disposition(
    result: &Result<ResultMsg, ControlError>,
) -> crate::telemetry::history::HistoryDisposition {
    use crate::telemetry::history::HistoryDisposition as D;
    match result {
        Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. })) => {
            D::Planned
        }
        Ok(
            ResultMsg::StillExported { .. }
            | ResultMsg::Executed { .. }
            | ResultMsg::Block(BlockOutcome::Completed { .. }),
        ) => D::Executed,
        Ok(ResultMsg::Verified(ev)) => match ev.verdict {
            Verdict::Confirmed { .. } => D::Verified,
            Verdict::Uncertain { .. } => D::AppliedUnverified,
            Verdict::Contradicted { .. } => D::Failed,
        },
        Ok(ResultMsg::AppliedUnverified { .. }) => D::AppliedUnverified,
        Ok(ResultMsg::Nack { .. }) => D::Blocked,
        Ok(ResultMsg::Failed(_)) | Ok(ResultMsg::Block(BlockOutcome::Aborted { .. })) => D::Failed,
        Err(ControlError::Blocked(_)) => D::Blocked,
        Err(ControlError::Model(ModelError::Cancelled)) => D::Cancelled,
        Err(_) => D::Failed,
    }
}

#[cfg(test)]
mod turnover_tests {
    use super::{spend_label, turnover};

    #[test]
    fn spend_label_shows_cents_cap_and_unpriced() {
        assert_eq!(spend_label(420_000, false, None), "Spent $0.42");
        assert_eq!(
            spend_label(1_234_567, true, Some(2_000_000)),
            "Spent $1.23 of $2.00 + unpriced"
        );
    }
    use crate::telemetry::HistoryStep;

    fn step(disposition: &str) -> HistoryStep {
        serde_json::from_value(serde_json::json!({
            "version": 1, "action": "click", "descriptor": "non_spatial",
            "display_ref": 0, "offset_ms": 0, "disposition": disposition,
            "confirmed": false, "dry_run": false
        }))
        .unwrap()
    }

    #[test]
    fn brief_counts_done_unchecked_and_failed_steps() {
        assert_eq!(turnover(&[], false, false), None);
        let steps = [step("verified"), step("applied_unverified"), step("failed")];
        let brief = turnover(&steps, true, false).unwrap();
        assert!(brief.contains("Done: 2 steps, 1 not checked."), "{brief}");
        assert!(brief.contains("1 step failed."));
        assert!(brief.contains("in progress"));
        let review = turnover(&[], false, true).unwrap();
        assert!(review.contains("No steps finished yet.") && review.contains("confirmation"));
    }
}
