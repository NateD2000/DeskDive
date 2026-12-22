use crate::overlay::ReviewPrompt;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewOrigin {
    PhysicalHud,
    PhysicalShortcut,
    /// Fork: a passkey answer from the enrolled phone, checked here.
    RemotePasskey,
}

/// Evidence for one presentation of a review. Only control can mint it after
/// checking physical HUD activation or an exclusively consumed shortcut.
///
/// ```compile_fail
/// use deskdive::control::{ReviewApproval, ReviewOrigin};
/// let _ = ReviewApproval {
///     review_id: 1,
///     presentation_id: 2,
///     origin: ReviewOrigin::PhysicalHud,
/// };
/// ```
pub struct ReviewApproval {
    review_id: u64,
    presentation_id: u64,
    origin: ReviewOrigin,
    proposal: ProposalOrigin,
    pub(super) still_source: Option<Box<Observation>>,
}

impl ReviewApproval {
    pub fn review_id(&self) -> u64 {
        self.review_id
    }

    pub fn presentation_id(&self) -> u64 {
        self.presentation_id
    }

    pub fn origin(&self) -> ReviewOrigin {
        self.origin
    }
}

pub(super) struct Pending {
    pub prompt: ReviewPrompt,
    pub update: Update,
    pub(super) pin: Option<ResolvedAction>,
    entry: Option<TextEntryEvidence>,
    pub(super) entry_watch: Option<BoxFuture<'static, ReviewRejection>>,
    origin: ProposalOrigin,
    tool: Option<String>,
    pub(super) grant: Option<GrantLease>,
    options: SubmitOptions,
    pub(super) withdrawn: bool,
}

impl Pending {
    pub(super) fn withdraw(&mut self, id: Option<&str>) -> bool {
        // A model may withdraw its own proposal. The prompt belongs to the user.
        if let Some(tool) = &self.tool
            && id.is_none_or(|id| id == tool)
        {
            self.withdrawn = true;
            return true;
        }
        false
    }

    pub(super) fn matches_withdrawal(&self, tool: &ToolCall) -> bool {
        self.origin == tool.origin && self.tool.as_ref() == Some(&tool.command_id)
    }
}

async fn check_entry(
    desktop: &dyn DesktopBackend,
    original: &TextEntryEvidence,
) -> Result<(), ReviewRejection> {
    match desktop.text_entry_evidence().await {
        Ok(live) if live == *original => Ok(()),
        Ok(TextEntryEvidence::Protected | TextEntryEvidence::Unavailable) | Err(_) => {
            Err(ReviewRejection::EntryBlocked)
        }
        Ok(_) => Err(ReviewRejection::FocusChanged),
    }
}

impl Work {
    async fn recheck_entry(
        &self,
        original: Option<&TextEntryEvidence>,
    ) -> Result<(), ControlError> {
        let Some(original) = original else {
            return Ok(());
        };
        self.wait(async {
            check_entry(self.desktop.as_ref(), original)
                .await
                .map_err(ControlError::ReviewRejected)
        })
        .await
    }
}

/// The kind of action only: a key chord or target could carry private text.
fn audit_label(action: &crate::overlay::ReviewAction) -> &'static str {
    use crate::overlay::ReviewAction as A;
    match action {
        A::StillExport => "still_export",
        A::Move => "move",
        A::Click { .. } => "click",
        A::Drag => "drag",
        A::Scroll { .. } => "scroll",
        A::Key { .. } => "key",
        A::Text { .. } => "text",
        A::Paste { .. } => "paste",
        A::Wait { .. } => "wait",
        A::LaunchApp => "launch",
        A::OpenUrl => "open_url",
        A::FocusWindow => "focus",
        A::File(_) => "file",
        A::Plan => "plan",
        A::Block { .. } => "block",
    }
}

impl Owner {
    pub(super) fn propose(
        &mut self,
        update: Update,
        mut reply: Destination,
        review_id: u64,
        entry: Option<TextEntryEvidence>,
    ) {
        if !self.permits(&reply.origin) {
            self.finish_step(reply, None, Ok(self.nack("Execution authority expired")));
            return;
        }
        let application = if let Some(TextEntryEvidence::UnknownFocus {
            application,
            window_id,
        }) = &entry
        {
            if self.config.unknown_text_focus != UnknownTextFocus::Confirm
                || application.trim().is_empty()
                || window_id.trim().is_empty()
            {
                self.review_observation = None;
                self.finish_step(
                    reply,
                    None,
                    Ok(ResultMsg::Failed("Text entry blocked".into())),
                );
                return;
            }
            Some(application.clone())
        } else {
            None
        };
        self.review_ctrl = false;
        self.status.state = Reviewing;
        self.escalate_if(crate::escalation::should_escalate(0, true));
        self.status.review_id = Some(review_id);
        let original_bounds = if reply.caller.is_some() {
            self.client_observation.as_ref().or(self.last.as_ref())
        } else {
            self.last.as_ref()
        }
        .map(|o| o.bounds);
        // An overlay can outlive a session. Review numbers restart, presentations do not.
        static NEXT_PRESENTATION_ID: AtomicU64 = AtomicU64::new(1);
        let presentation_id =
            NEXT_PRESENTATION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut work = self.work();
        work.capture_request = self.target_capture(&reply);
        let timeout = self.config.review_timeout;
        let prompt = ReviewPrompt {
            presentation_id,
            review_id,
            // The overlay needs an absolute bound even during its first draw.
            // The owner only arms the operator timer when the pin is ready.
            deadline: work.ctx.deadline,
            details: gate::details(&update, application),
        };
        crate::audit::record(
            "approval_requested",
            serde_json::json!({"session": self.status.session_id, "review": review_id,
                "action": audit_label(&prompt.details.action)}),
        );
        // Poll only while the card is idle. The owner still services takeover,
        // cancellation and the original deadline while AX is in flight.
        let entry_watch = entry.clone().map(|original| {
            let desktop = self.desktop.clone();
            Box::pin(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if let Err(reason) = check_entry(desktop.as_ref(), &original).await {
                        return reason;
                    }
                }
            }) as BoxFuture<'static, _>
        });
        self.pending = Some(Pending {
            prompt: prompt.clone(),
            update: update.clone(),
            pin: None,
            entry: entry.clone(),
            entry_watch,
            origin: reply.origin.clone(),
            tool: reply.tool.take(),
            grant: reply.grant.take(),
            options: reply.options,
            withdrawn: false,
        });
        let mut scene = self.scene();
        let context = self.hud_context();
        let phone = self.runtime.phone.clone().filter(|phone| phone.available());
        let app_trust = self.config.app_trust.clone();
        let note = self.phone_note.take();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.desktop.release_all_inputs()).await?;
                let frame = work.capture(work.capture_request.clone()).await?;
                if let Some(TextEntryEvidence::UnknownFocus {
                    application,
                    window_id,
                }) = &entry
                    && !frame.active_window.as_ref().is_some_and(|window| {
                        window.app.as_ref() == Some(application) && window.id == *window_id
                    })
                {
                    return Err(ControlError::ReviewRejected(ReviewRejection::FocusChanged));
                }
                scene.bounds = frame.bounds;
                let pin = match update {
                    Update::Ready(Action::Wait(delay)) => ResolvedAction::wait(&frame, delay),
                    _ => {
                        work.resolve(&update, &frame, original_bounds.unwrap_or(frame.bounds))
                            .await?
                    }
                };
                if !gate::on_display(&pin, &frame.monitors) {
                    return Err(ControlError::InvalidRequest(
                        "Target outside captured display".into(),
                    ));
                }
                work.recheck_entry(entry.as_ref()).await?;
                let ask = phone.as_ref().and_then(|phone| {
                    ask_phone(phone, &update, &frame, &pin, &prompt, &app_trust, note)
                });
                let timeout = phone
                    .filter(|_| ask.is_some())
                    .map_or(timeout, |p| p.window);
                work.present_review(scene, context, prompt, pin.preview(), timeout)
                    .await?;
                Ok((pin, ask))
            }
            .await;
            (work, Completion::Proposed(reply, result))
        }));
    }

    pub(super) async fn cancel_review(&mut self, id: u64) -> Result<(), ControlError> {
        if self.status.review_id != Some(id) {
            return Err(ControlError::InvalidRequest("No matching review".into()));
        }
        self.pause_for(PauseCause::Operator).await
    }

    pub(super) fn finish_review(
        &mut self,
        approval: ReviewApproval,
        reply: Option<Destination>,
        result: Result<ResultMsg, ControlError>,
    ) {
        self.finalize_active_step(&result);
        crate::audit::record(
            "approval_result",
            serde_json::json!({"session": self.status.session_id,
                "review": approval.review_id(),
                "result": super::session::step_disposition(&result)}),
        );
        let outcome_result = result.map_err(Arc::new);
        // The original submitter has already received its Nack. The brain and
        // instant command consume the same message as an unreviewed action.
        let mut message = match &outcome_result {
            Ok(message) => message.clone(),
            Err(error) => ResultMsg::Failed(error.to_string()),
        };
        if let Some(mut run) = self.block.take()
            && let std::ops::ControlFlow::Break(block_msg) =
                run.advance(Ok(message.clone()), self.status.state)
        {
            message = block_msg;
        }
        if let Some(reply) = reply {
            self.respond(reply, Ok(message));
        }
        let _ = self.outcomes.send((approval.review_id(), outcome_result));
    }

    pub(super) async fn reject_review(&mut self, reason: ReviewRejection) -> ResultMsg {
        let _ = self.pause_for(PauseCause::Review(reason)).await;
        let message = match reason {
            ReviewRejection::Withdrawn => "Tool call cancelled before confirmation",
            ReviewRejection::Expired => "Review expired",
            ReviewRejection::AuthorityLost => "Execution authority expired",
            _ => crate::ui_copy::ERR_DRIFT_CANCELLED,
        };
        ResultMsg::Failed(message.into())
    }

    async fn refuse_withdrawn(&mut self, approval: ReviewApproval) {
        let failure = self.reject_review(ReviewRejection::Withdrawn).await;
        self.finish_review(approval, None, Ok(failure));
    }

    pub(super) async fn activate_review(&mut self, id: u64, origin: ReviewOrigin) {
        if origin == ReviewOrigin::PhysicalShortcut
            && !self.desktop.capabilities().keyboard_confirmation
        {
            self.report_error("Keyboard confirmation unavailable. Click Confirm on the desktop.");
            return;
        }
        let Some(pending) = self.pending.as_ref().filter(|pending| {
            pending.prompt.review_id == id
                && Instant::now() < pending.prompt.deadline
                && self.permits(&pending.origin)
                && self.intervention_available()
        }) else {
            let _ = self.outcomes.send((
                id,
                Err(Arc::new(ControlError::InvalidRequest(
                    "No matching review".into(),
                ))),
            ));
            return;
        };
        // The first eligible activation owns recheck. Cancel remains independent.
        if self.job.is_some() {
            return;
        }
        let approval = ReviewApproval {
            review_id: id,
            presentation_id: pending.prompt.presentation_id,
            origin,
            proposal: pending.origin.clone(),
            still_source: self
                .last
                .as_ref()
                .filter(|_| matches!(pending.update, Update::StillExport))
                .cloned()
                .map(Box::new),
        };
        if pending.withdrawn {
            self.refuse_withdrawn(approval).await;
            return;
        }
        let Some(pin) = pending.pin.clone() else {
            return;
        };
        // Answered here or there; the phone is not asked again for this one.
        self.phone_wait = None;
        if origin != ReviewOrigin::RemotePasskey
            && let Some(phone) = &self.runtime.phone
        {
            phone.desk_confirmed();
        }
        crate::audit::record(
            "approval_given",
            serde_json::json!({"session": self.status.session_id, "review": id,
                "by": format!("{origin:?}")}),
        );
        let entry = pending.entry.clone();
        let baseline = (pin.observation_id, pin.bounds);
        let mut work = self.work();
        let mut scene = self.scene();
        scene.pill = PillState::Running;
        let context = self.hud_context();
        self.job = Some(Box::pin(async move {
            let result = async {
                let Some(before) = work
                    .last
                    .clone()
                    .filter(|o| (o.observation_id, o.bounds) == baseline)
                else {
                    return Err(ControlError::ReviewRejected(
                        ReviewRejection::EvidenceUnavailable,
                    ));
                };
                let after = work.capture(work.capture_request.clone()).await?;
                gate::recheck(&before, &after, &pin).map_err(ControlError::ReviewRejected)?;
                work.recheck_entry(entry.as_ref()).await?;
                work.wait(work.overlay.present_hud(scene, context)).await?;
                // Keep the original evidence, withdrawal and deadline live
                // through the last capture, before handing off to execution.
                work.refresh_review(&before, &pin).await?;
                work.recheck_entry(entry.as_ref()).await
            }
            .await;
            (work, Completion::Rechecked(approval, result))
        }));
    }

    pub(super) async fn rechecked(
        &mut self,
        approval: ReviewApproval,
        result: Result<(), ControlError>,
    ) {
        let pending = self
            .pending
            .take()
            .expect("recheck belongs to active review");
        // A withdrawal can also arrive during the asynchronous screen capture.
        if pending.withdrawn {
            self.refuse_withdrawn(approval).await;
            return;
        }
        let reply = Destination {
            options: pending.options,
            still: matches!(pending.update, Update::StillExport),
            tool: pending.tool,
            grant: pending.grant,
            ..Destination::new(pending.origin)
        };
        self.status.review_id = None;
        let pin = pending
            .pin
            .expect("only a presented review can be approved");
        let reason = match result {
            Ok(()) if Instant::now() >= pending.prompt.deadline => ReviewRejection::Expired,
            Ok(())
                if !self.permits(&approval.proposal)
                    || approval.proposal != reply.origin
                    || !self.intervention_available()
                    || approval.presentation_id() != pending.prompt.presentation_id =>
            {
                ReviewRejection::AuthorityLost
            }
            Ok(()) => {
                self.status.state = Running;
                if let ResolvedStep::Plan(steps) = &pin.step {
                    self.plan = Some(crate::control::plan::Approved::new(steps.clone()));
                }
                self.execute(pending.update, reply, Some((approval, pin, pending.entry)));
                return;
            }
            // A late approval found the screen changed: show the phone the new one.
            Err(ControlError::ReviewRejected(
                ReviewRejection::FocusChanged
                | ReviewRejection::DisplayChanged
                | ReviewRejection::TargetChanged,
            )) if approval.origin() == ReviewOrigin::RemotePasskey
                && self.runtime.phone.as_ref().is_some_and(|p| p.available())
                && self.permits(&reply.origin) =>
            {
                self.pending = None;
                self.phone_note = Some("The screen changed, so approve again.");
                self.propose(pending.update, reply, approval.review_id(), pending.entry);
                return;
            }
            Err(ControlError::ReviewRejected(reason)) => reason,
            Err(error) => {
                self.report_error(&error);
                let _ = self
                    .pause_for(PauseCause::Review(ReviewRejection::EvidenceUnavailable))
                    .await;
                self.finish_review(approval, Some(reply), Err(error));
                return;
            }
        };
        let failure = self.reject_review(reason).await;
        self.finish_review(approval, Some(reply), Ok(failure));
    }
}

impl Owner {
    pub(super) async fn phone_answered(&mut self, answer: crate::remote::phone::Answer) {
        use crate::remote::phone::Answer;
        let Some(pending) = &self.pending else {
            return;
        };
        let (review_id, presentation_id) =
            (pending.prompt.review_id, pending.prompt.presentation_id);
        match answer {
            Answer::Approved(approval)
                if approval.review_id() == review_id
                    && approval.presentation_id() == presentation_id =>
            {
                self.activate_review(review_id, ReviewOrigin::RemotePasskey)
                    .await;
            }
            Answer::Approved(_) | Answer::Denied => {
                let _ = self.cancel_review(review_id).await;
            }
            // The desk can still decide until the time runs out.
            Answer::Nothing => {}
        }
    }
}

/// What to show the phone, when it may approve this review at all.
fn ask_phone(
    phone: &crate::remote::phone::Phone,
    update: &Update,
    frame: &Observation,
    pin: &ResolvedAction,
    prompt: &ReviewPrompt,
    app_trust: &std::collections::BTreeMap<String, ExecutionMode>,
    note: Option<&'static str>,
) -> Option<crate::remote::phone::Ask> {
    let window = frame.active_window.as_ref()?;
    let process = crate::desktop::window_process(window);
    let tier = crate::control::tier::tier(
        update,
        Some(window),
        process.as_deref(),
        app_trust,
        &phone.local_only_apps,
    );
    (tier == crate::control::tier::Tier::Remote).then(|| crate::remote::phone::Ask {
        review_id: prompt.review_id,
        presentation_id: prompt.presentation_id,
        action: gate::summary(update),
        app: window.app.clone().unwrap_or_else(|| window.title.clone()),
        note,
        image: picture(frame, pin, window.bounds),
    })
}

/// A small JPEG of the screen around the target, or the window's middle.
fn picture(
    frame: &Observation,
    pin: &ResolvedAction,
    window: Option<crate::desktop::Rect>,
) -> Option<Vec<u8>> {
    let (x, y) = match &pin.step {
        ResolvedStep::Click { target, .. }
        | ResolvedStep::Scroll { target, .. }
        | ResolvedStep::Move(target) => target.point,
        _ => {
            let w = window?;
            (w.x + w.width as i32 / 2, w.y + w.height as i32 / 2)
        }
    };
    let (image, bounds) = (&frame.frame, frame.bounds);
    if bounds.width == 0 || bounds.height == 0 {
        return None;
    }
    let scale = f64::from(image.width()) / f64::from(bounds.width);
    let (w, h) = (image.width().min(480), image.height().min(270));
    let at = |p: i32, origin: i32, size: u32, max: u32| {
        let p = (f64::from(p - origin) * scale) as i64 - i64::from(size / 2);
        p.clamp(0, i64::from(max - size)) as u32
    };
    let part = image::imageops::crop_imm(
        image.as_ref(),
        at(x, bounds.x, w, image.width()),
        at(y, bounds.y, h, image.height()),
        w,
        h,
    )
    .to_image();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 60)
        .encode_image(&image::DynamicImage::ImageRgba8(part).to_rgb8())
        .ok()?;
    Some(jpeg)
}
