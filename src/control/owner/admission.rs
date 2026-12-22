use super::{Action, ControlError, Duration, Reason, Target, Update, Work, gate};
use crate::control::ExecutionMode;
use crate::desktop::{InterventionSource, TextEntryEvidence};
use crate::models::{
    ModelError, RiskEscalation, RiskInput,
    motor::{is_explicit, is_explicit_query},
};

/// Points and pixel bounds refer to the frame the model saw. Descriptive
/// queries can be resolved against a fresh capture on the first turn.
pub(super) fn uses_frame_coordinates(update: &Update) -> bool {
    match update {
        Update::SceneDelta { changes, .. } => !changes.is_empty(),
        Update::SemanticAction { intent, target, .. }
            if intent.eq_ignore_ascii_case("click") || gate::destructive(intent) =>
        {
            let query = if target.trim().is_empty() {
                intent
            } else {
                target
            };
            is_explicit_query(query)
        }
        Update::Ready(action) => match action {
            Action::Click { target, .. }
            | Action::Move { target }
            | Action::Scroll { target, .. }
            | Action::Inspect {
                target: Some(target),
            } => is_explicit(target),
            Action::Drag { from, to } => is_explicit(from) || is_explicit(to),
            Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. } => true,
            Action::Inspect { target: None }
            | Action::Clear
            | Action::Stop
            | Action::Wait(_)
            | Action::Key { .. }
            | Action::Text(_) => false,
        },
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| uses_frame_coordinates(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

/// Final disposition of one step, including the repeat guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Allow,
    /// Fork: allowed although the session confirms every step, because the user
    /// approved it in a plan or set this app to standard.
    Waived,
    Plan(crate::control::ResolvedAction),
    Review {
        review_id: u64,
    },
    Block(Reason),
    /// Fork: pause the session so the user types this themselves.
    HandBack(Reason),
    RepeatBlocked,
}

pub(super) struct SafetyAdmission {
    pub review_id: u64,
    pub repeated: bool,
    /// The next step of a plan the user already confirmed.
    pub planned: bool,
    pub visual_context: bool,
    pub app_trust: std::sync::Arc<std::collections::BTreeMap<String, ExecutionMode>>,
    pub sensitive_handback: bool,
    pub trust_advice: bool,
}

pub(super) const HANDBACK: &str = "This looks like a sign-in, payment or verification \
field, so DeskDive paused. Type it yourself, then resume.";

/// Fork: typing into a window whose title says sign-in, payment or a one-time code.
/// shortcut: title words only, no per-control password detection; add UI
/// Automation IsPassword when perception lands.
fn typing(update: &Update) -> bool {
    keyboard_only(update) && !matches!(update, Update::Ready(Action::Wait(_)))
        || matches!(update, Update::Block(block) if block.steps().iter().any(|step| matches!(
            step,
            crate::control::ActionBlockStep::TypeText { .. }
                | crate::control::ActionBlockStep::PressKey { .. }
        )))
}

pub(super) fn sensitive_typing(
    update: &Update,
    window: Option<&crate::desktop::WindowInfo>,
) -> bool {
    window.is_some_and(|window| typing(update) && sensitive_title(window))
}

/// Whether the title says sign-in, payment or a one-time code.
pub(in crate::control) fn sensitive_title(window: &crate::desktop::WindowInfo) -> bool {
    let title = window.title.to_lowercase();
    [
        "password",
        "passcode",
        "sign in",
        "sign-in",
        "signin",
        "log in",
        "login",
        "verification",
        "verify",
        "2-step",
        "two-factor",
        "2fa",
        "one-time",
        "authenticat",
        "checkout",
        "payment",
        "billing",
        "credit card",
    ]
    .iter()
    .any(|term| title.contains(term))
}

fn keyboard_only(update: &Update) -> bool {
    matches!(
        update,
        Update::Ready(Action::Text(_) | Action::Key { .. } | Action::Wait(_))
    )
}

/// Whether `key` names the program that owns the window. Keys may leave out
/// ".exe": "Code" or "Code.exe".
pub(in crate::control) fn names_app(
    key: &str,
    window: &crate::desktop::WindowInfo,
    process: &str,
) -> bool {
    let program = process.strip_suffix(".exe").unwrap_or(process);
    key.eq_ignore_ascii_case(window.app.as_deref().unwrap_or_default())
        || (!program.is_empty()
            && (key.eq_ignore_ascii_case(process) || key.eq_ignore_ascii_case(program)))
}

/// Fork: the strictest per-app mode that matches the focused window. Rules only
/// relax by the app name, which a web page can't set. Stricter rules also match
/// title text, so "Chase" in a browser title confirms every step.
pub(super) fn app_mode(
    rules: &std::collections::BTreeMap<String, ExecutionMode>,
    window: Option<&crate::desktop::WindowInfo>,
    process: Option<&str>,
) -> Option<ExecutionMode> {
    let window = window?;
    let process = process.unwrap_or_default();
    let title = window.title.to_lowercase();
    rules
        .iter()
        .filter(|(key, mode)| {
            names_app(key, window, process)
                || (**mode > ExecutionMode::Standard && title.contains(&key.to_lowercase()))
        })
        .map(|(_, mode)| *mode)
        .max()
}

// A risk check needs fresh evidence without replacing a caller's observation.
async fn risk_capture(work: &mut Work) -> Result<super::Observation, ControlError> {
    let request = work.capture_request.clone();
    if work.last.is_some() {
        work.capture_raw(request, None).await
    } else {
        work.capture(request).await
    }
}

impl SafetyAdmission {
    pub async fn decide(
        &self,
        update: &Update,
        work: &mut Work,
    ) -> Result<AdmissionDecision, ControlError> {
        super::ControlValidation::update(update)?;
        let mode = work.ctx.execution_mode;
        if mode == ExecutionMode::Guide {
            return Ok(AdmissionDecision::Block(
                "Desktop input is disabled in Guide mode".into(),
            ));
        }
        // Say no to a bad path now. Later, in review, it would pause the session.
        if let Update::SemanticAction { intent, target, .. } = update
            && crate::control::files::label(intent).is_some()
            && let Err(reason) = crate::control::files::plan(intent, target)
        {
            return Ok(AdmissionDecision::Block(reason));
        }
        if let Update::SemanticAction { intent, target, .. } = update
            && crate::control::plan::is_plan(intent)
            && let Err(reason) = crate::control::plan::parse(target)
        {
            return Ok(AdmissionDecision::Block(reason));
        }
        if mode == ExecutionMode::DryRun {
            let frame = work.before().await?;
            let action = match update {
                Update::Ready(Action::Wait(delay)) => super::ResolvedAction::wait(&frame, *delay),
                _ => work.resolve(update, &frame, frame.bounds).await?,
            };
            return Ok(AdmissionDecision::Plan(action));
        }
        if self.repeated {
            return Ok(AdmissionDecision::RepeatBlocked);
        }
        // Per-app trust needs fresh focus evidence. Without it the global mode
        // stands. Handback alone reuses the last frame so the pill doesn't flicker.
        let window = if !self.app_trust.is_empty() {
            match risk_capture(work).await {
                Ok(obs) => obs.active_window,
                Err(ControlError::Desktop(_)) => None,
                Err(error) => return Err(error),
            }
        } else {
            work.last.as_ref().and_then(|obs| obs.active_window.clone())
        };
        if self.sensitive_handback && sensitive_typing(update, window.as_ref()) {
            return Ok(AdmissionDecision::HandBack(HANDBACK.into()));
        }
        let mut planned = self.planned;
        let mode = if self.app_trust.is_empty() {
            mode
        } else {
            let process = window.as_ref().and_then(crate::desktop::window_process);
            let rule = app_mode(&self.app_trust, window.as_ref(), process.as_deref());
            // An app set to confirm every step keeps doing so.
            planned &= rule != Some(ExecutionMode::StepConfirm);
            match rule {
                // Pointer input can land outside the focused window, so only
                // keyboard input is relaxed by the focused app.
                Some(app) if app < mode && !keyboard_only(update) => mode,
                Some(app) => app,
                None => {
                    if self.trust_advice
                        && let Some(process) = process.as_deref()
                    {
                        crate::trust_advice::note_unlisted(process);
                    }
                    mode
                }
            }
        };
        let entry = if gate::protected_entry(update)
            && work
                .desktop
                .capabilities()
                .intervention
                .is_some_and(|monitor| monitor.source == InterventionSource::QuartzEventTap)
        {
            match work.wait(work.desktop.text_entry_evidence()).await? {
                TextEntryEvidence::Clear => Some(TextEntryEvidence::Clear),
                focus @ TextEntryEvidence::UnknownFocus { .. } => Some(focus),
                TextEntryEvidence::Protected | TextEntryEvidence::Unavailable => {
                    return Ok(AdmissionDecision::Block("Text entry blocked".into()));
                }
            }
        } else {
            None
        };
        let floor = if (mode == ExecutionMode::StepConfirm && !planned)
            || matches!(entry, Some(TextEntryEvidence::UnknownFocus { .. }))
        {
            true
        } else if gate::single_backspace(update) {
            !gate::editable(&work.capture(work.capture_request.clone()).await?)
        } else {
            gate::requires_review(update)
        };
        let allowed = if work.ctx.execution_mode == ExecutionMode::StepConfirm {
            AdmissionDecision::Waived
        } else {
            AdmissionDecision::Allow
        };
        if planned && !floor {
            return Ok(allowed);
        }
        // A decider never receives an opportunity to waive the mandatory floor.
        if !floor {
            let (editable, frame) = match update {
                Update::Ready(Action::Text(_)) if mode == ExecutionMode::Standard => {
                    // Focus evidence is optional: unavailable capture stays None (fail-closed)
                    // instead of aborting before execution or post-action verification.
                    let editable = match risk_capture(work).await {
                        Ok(obs) => Some(gate::editable(&obs)),
                        Err(ControlError::Desktop(_)) => None,
                        Err(error) => return Err(error),
                    };
                    (editable, None)
                }
                Update::Ready(Action::Click {
                    target: Target::Point(_),
                    ..
                }) if self.visual_context => (None, Some(risk_capture(work).await?.frame)),
                _ => (None, None),
            };
            let input = RiskInput {
                update: update.clone(),
                frame,
            };
            match work
                .decide(|decider, ctx| decider.risk_escalation_with_focus(ctx, input, editable))
                .await
            {
                Ok(RiskEscalation::Allow) => return Ok(allowed),
                Ok(RiskEscalation::Review) | Err(ModelError::DeadlineExceeded) => {}
                Err(ModelError::Transport(reason)) => {
                    tracing::warn!(%reason, "Risk advice unavailable, requesting review");
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            work.decider_calls_saved += 1;
        }
        work.entry = entry;
        Ok(AdmissionDecision::Review {
            review_id: self.review_id,
        })
    }
}

impl super::ResolvedAction {
    pub(super) fn wait(frame: &super::Observation, delay: Duration) -> Self {
        Self {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step: super::ResolvedStep::Wait(delay),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::WindowInfo;
    use std::collections::BTreeMap;

    fn window(app: &str, title: &str) -> WindowInfo {
        WindowInfo {
            id: "1".into(),
            title: title.into(),
            app: Some(app.into()),
            editable: None,
            bounds: None,
        }
    }

    #[test]
    fn app_trust_relaxes_by_app_only_and_tightens_by_title() {
        let rules = BTreeMap::from([
            ("Notepad".to_string(), ExecutionMode::Standard),
            ("Chase".to_string(), ExecutionMode::StepConfirm),
        ]);
        let mode = |app, title| app_mode(&rules, Some(&window(app, title)), None);
        // Program names match too, with or without ".exe".
        let code = BTreeMap::from([("Code".to_string(), ExecutionMode::Standard)]);
        let w = window("Chrome_WidgetWin_1", "main.rs - VS Code");
        assert_eq!(
            app_mode(&code, Some(&w), Some("Code.exe")),
            Some(ExecutionMode::Standard)
        );
        assert_eq!(app_mode(&code, Some(&w), Some("chrome.exe")), None);
        assert_eq!(mode("notepad", "Untitled"), Some(ExecutionMode::Standard));
        // A page titled "Notepad" can't relax the browser.
        assert_eq!(mode("Chrome_WidgetWin_1", "Notepad"), None);
        assert_eq!(
            mode("Chrome_WidgetWin_1", "chase.com - Accounts"),
            Some(ExecutionMode::StepConfirm)
        );
        // Strictest match wins.
        assert_eq!(
            mode("Notepad", "Chase notes"),
            Some(ExecutionMode::StepConfirm)
        );
        assert_eq!(app_mode(&rules, None, None), None);
    }

    #[test]
    fn app_trust_config_accepts_only_standard_or_step_confirm() {
        use crate::config::AppConfig;
        let ok = AppConfig::from_toml_str(
            "version = 1\n[routing]\n[control.app_trust]\nNotepad = \"standard\"\nChase = \"step_confirm\"\n",
        )
        .unwrap();
        assert_eq!(ok.control.app_trust.len(), 2);
        assert!(
            AppConfig::from_toml_str(
                "version = 1\n[routing]\n[control.app_trust]\nX = \"dry_run\"\n"
            )
            .is_err()
        );
        assert!(
            AppConfig::from_toml_str(
                "version = 1\n[routing]\n[control.app_trust]\n\" \" = \"standard\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn typing_into_sign_in_or_payment_windows_hands_back() {
        let text = Update::Ready(Action::Text("hunter2".into()));
        let sign_in = window("Chrome_WidgetWin_1", "Sign in - Google Accounts");
        assert!(sensitive_typing(&text, Some(&sign_in)));
        assert!(sensitive_typing(
            &text,
            Some(&window("x", "Checkout | Store"))
        ));
        assert!(!sensitive_typing(
            &text,
            Some(&window("Notepad", "Untitled"))
        ));
        // Clicking a sign-in page is fine; only typing hands back.
        assert!(!sensitive_typing(
            &Update::Ready(Action::Clear),
            Some(&sign_in)
        ));
        assert!(!sensitive_typing(&text, None));
    }

    #[test]
    fn only_keyboard_input_can_be_relaxed_by_focus() {
        assert!(keyboard_only(&Update::Ready(Action::Text("hi".into()))));
        assert!(!keyboard_only(&Update::Ready(Action::Clear)));
    }
}
