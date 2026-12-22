//! Destructive proposals are held before any desktop input or native launch.
use super::*;

impl ControlConfig {
    /// Apply a more restrictive override before handing the configuration to
    /// the owner. No model update or client envelope can change this floor.
    pub fn restrict_execution_mode(&mut self, proposed: ExecutionMode) {
        if proposed.is_stricter_than(self.execution_mode) {
            self.execution_mode = proposed;
        }
    }
}

pub(super) const INEFFECTIVE_REASON: &str =
    "Paused after three actions without screen or focus progress";

#[derive(Default)]
pub(super) struct ProgressGuard {
    ineffective: u8,
    pending: Option<(bool, Observation)>,
}

pub(super) enum ActionProgress {
    Compared(bool),
    AwaitingCapture {
        is_move: bool,
        before: Box<Observation>,
    },
}

impl ProgressGuard {
    pub fn can_defer(&self) -> bool {
        self.ineffective < 2 && self.pending.is_none()
    }

    pub fn awaiting_capture(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns true when this frame settled a deferred action.
    pub fn captured(&mut self, frame: &Observation) -> bool {
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, before)| before.observation_id != frame.observation_id)
            && let Some((is_move, before)) = self.pending.take()
        {
            // Only the first two samples may wait for the next capture.
            self.record(ActionProgress::Compared(progressed_for(
                is_move, &before, frame,
            )));
            return true;
        }
        false
    }

    pub fn observe(&mut self, before: &Observation, after: &Observation) {
        if self.ineffective > 0 && progressed(before, after) {
            self.ineffective = 0;
        }
    }

    pub fn record(&mut self, sample: ActionProgress) -> bool {
        let progress = match sample {
            ActionProgress::Compared(value) => value,
            ActionProgress::AwaitingCapture { is_move, before } => {
                self.pending = Some((is_move, *before));
                return false;
            }
        };
        self.ineffective = if progress {
            0
        } else {
            self.ineffective.saturating_add(1)
        };
        self.ineffective >= 3
    }
}

pub(super) fn progressed_for(is_move: bool, before: &Observation, after: &Observation) -> bool {
    if is_move
        && let (Some(prev), Some(next)) = (before.pointer, after.pointer)
        && (prev.point.x - next.point.x).hypot(prev.point.y - next.point.y) > 1e-3
    {
        return true;
    }
    progressed(before, after)
}

pub(super) fn progressed(before: &Observation, after: &Observation) -> bool {
    use crate::frame::{FrameGate, OsDelta, RoiComparison};
    // FrameGate owns the 256x160 signatures. Check actual pixels as well:
    // a caret can change a bin, and a small edit can vanish in its average.
    let mut frames = FrameGate::default();
    frames.observe(before);
    frames.mark_sent(before.observation_id);
    let delta = frames.observe(after);
    delta.os_delta != OsDelta::default()
        || before.monitors != after.monitors
        || matches!(
            frames.compare_roi(before, after, delta.dirty_rect.unwrap_or(before.bounds)),
            RoiComparison::MeaningfulChange
        )
}

const REPEAT_ACTION_LIMIT: usize = 4;
const REPEAT_CLICK_TOLERANCE: f64 = 0.008 + 1e-9;

#[derive(Default)]
pub(super) struct RepeatGuard {
    last: Option<Update>,
    streak: usize,
}

impl RepeatGuard {
    pub(super) fn blocks(&mut self, update: &Update) -> bool {
        if self
            .last
            .as_ref()
            .is_some_and(|last| identical(last, update))
        {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 1;
        }
        self.last = Some(update.clone());
        self.streak >= REPEAT_ACTION_LIMIT
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

fn identical(a: &Update, b: &Update) -> bool {
    match (a, b) {
        (
            Update::Ready(Action::Click {
                target: Target::Point(a),
                button: a_button,
                count: a_count,
            }),
            Update::Ready(Action::Click {
                target: Target::Point(b),
                button: b_button,
                count: b_count,
            }),
        ) => {
            a_button == b_button
                && a_count == b_count
                && (a.x - b.x).abs() <= REPEAT_CLICK_TOLERANCE
                && (a.y - b.y).abs() <= REPEAT_CLICK_TOLERANCE
        }
        _ => a == b,
    }
}

/// Local control verbs are never forwarded as remote prompts. Authority for
/// the memory store still comes exclusively from the stamped ingress origin.
pub(super) fn local_command(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let Some(verb) = words.next() else {
        return false;
    };
    match verb
        .trim_start_matches('/')
        .trim_end_matches(':')
        .to_ascii_lowercase()
        .as_str()
    {
        "remember" | "reset_session" | "resetsession" | "reset-session" | "reset_safety" => true,
        "reset" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("session") || s.eq_ignore_ascii_case("safety")),
        "write" | "append" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("memory.md")),
        _ => false,
    }
}

fn shell(text: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|word| {
            matches!(
                word,
                "rm" | "rmdir"
                    | "del"
                    | "erase"
                    | "shred"
                    | "unlink"
                    | "mkfs"
                    | "dd"
                    | "wipefs"
                    | "truncate"
                    | "chmod"
                    | "chown"
                    | "chgrp"
                    | "setfacl"
                    | "remove-item"
                    | "diskpart"
                    | "icacls"
                    | "revoke"
                    | "grant"
            )
        })
}

pub(super) fn destructive(label: &str) -> bool {
    // These labels are often embedded in unsegmented button text.
    if [
        "删除", "刪除", "移除", "清空", "支付", "付款", "转账", "轉帳", "发送", "發送", "确认",
        "確認", "提交", "覆盖", "覆蓋", "购买", "購買", "授权", "授權", "削除", "送信", "支払",
        "購入", "삭제", "전송", "결제",
    ]
    .iter()
    .any(|word| label.contains(word))
    {
        return true;
    }
    label
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() || matches!(c, '\u{3400}'..='\u{9fff}'))
        .any(|word| {
            matches!(
                word,
                "delete"
                    | "eliminar"
                    | "borrar"
                    | "enviar"
                    | "pagar"
                    | "comprar"
                    | "supprimer"
                    | "effacer"
                    | "envoyer"
                    | "payer"
                    | "acheter"
                    | "löschen"
                    | "senden"
                    | "bezahlen"
                    | "kaufen"
                    | "excluir"
                    | "apagar"
                    | "удалить"
                    | "отправить"
                    | "оплатить"
                    | "очистить"
                    | "купить"
                    | "подтвердить"
                    | "разрешить"
                    | "перевести"
                    | "опубликовать"
                    | "перезаписать"
                    | "remove"
                    | "trash"
                    | "erase"
                    | "send"
                    | "submit"
                    | "purchase"
                    | "buy"
                    | "pay"
                    | "checkout"
                    | "publish"
                    | "grant"
                    | "revoke"
                    | "permissions"
                    | "permission"
                    | "approve"
                    | "allow"
                    | "filedelete"
                    | "externalsend"
                    | "terminalexec"
                    | "exec"
                    | "execute"
                    | "shell"
                    | "terminal"
            )
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    ReadOnly,
    DesktopInput,
    StillExport,
}

pub(super) fn effect(update: &Update) -> Effect {
    match update {
        _ if super::success::target(update).is_some() => Effect::ReadOnly,
        // It writes a note; nothing runs until the user starts it.
        _ if super::handoff::target(update).is_some() => Effect::ReadOnly,
        Update::StillExport => Effect::StillExport,
        Update::SemanticAction { .. } | Update::Block(_) => Effect::DesktopInput,
        Update::Ready(action) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
            | Action::Key { .. }
            | Action::Text(_) => Effect::DesktopInput,
            Action::Inspect { .. }
            | Action::Wait(_)
            | Action::Stop
            | Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. }
            | Action::Clear => Effect::ReadOnly,
        },
        Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_) | Update::SceneDelta { .. } => {
            Effect::ReadOnly
        }
    }
}

pub(super) fn single_backspace(update: &Update) -> bool {
    matches!(update, Update::Ready(Action::Key { chord }) if matches!(chord.as_slice(), [key] if key.eq_ignore_ascii_case("backspace")))
}

fn printable(key: &str) -> bool {
    key.eq_ignore_ascii_case("space")
        || (key.chars().count() == 1 && !key.starts_with(char::is_control))
}

fn command_modifier(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "cmd" | "command" | "meta" | "super" | "win"
    )
}

pub(super) fn protected_entry(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Text(_)) => true,
        Update::SemanticAction { intent, .. } => intent.eq_ignore_ascii_case("clipboard_paste"),
        Update::Ready(Action::Key { chord }) => {
            let command = chord
                .iter()
                .position(|key| command_modifier(key))
                .unwrap_or(chord.len());
            chord[..command].iter().any(|key| printable(key))
                || chord[command..]
                    .iter()
                    .any(|key| key.eq_ignore_ascii_case("v"))
        }
        _ => false,
    }
}

pub(super) fn editable(observation: &Observation) -> bool {
    observation
        .active_window
        .as_ref()
        .and_then(|window| window.editable)
        == Some(true)
}

/// Control, invisible and text-reversing characters could disguise text on a card.
pub(super) fn disguises(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

fn has_control_key(text: &str) -> bool {
    text.contains(['\r', '\n', '\x08', '\x7f'])
}

pub(super) fn requires_review(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Key { chord }) => {
            let chord = chord.join("+").to_ascii_lowercase();
            let keys = chord
                .split(['+', ' '])
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            let command = keys.iter().any(|key| {
                matches!(
                    *key,
                    "ctrl" | "control" | "cmd" | "meta" | "command" | "super" | "win"
                )
            });
            keys.iter().any(|key| {
                matches!(
                    *key,
                    "delete" | "del" | "backspace" | "enter" | "return" | "kp_enter"
                ) || (command && matches!(*key, "w" | "q"))
                    || (keys.contains(&"alt") && *key == "f4")
            })
        }
        Update::Ready(Action::Text(text)) => shell(text) || has_control_key(text),
        Update::Ready(
            Action::Click {
                target: Target::Query(label),
                ..
            }
            | Action::Drag {
                to: Target::Query(label),
                ..
            },
        ) => destructive(label),
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            // A page could talk the model into a move or copy; a folder is harmless.
            matches!(super::files::label(intent), Some("Move file" | "Copy file"))
                || super::plan::is_plan(intent)
                || destructive(intent)
                || shell(intent)
                || shell(target)
                || destructive(target)
                || destructive(expected_effect)
                || (intent.eq_ignore_ascii_case("clipboard_paste") && has_control_key(target))
        }
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| requires_review(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

pub(super) fn summary(update: &Update) -> String {
    let detail = match update {
        Update::Block(block) => format!("Run {} steps", block.steps().len()),
        Update::Ready(Action::Key { chord }) => chord.join("+"),
        Update::Ready(Action::Wait(delay)) => format!("Wait {} ms", delay.as_millis()),
        Update::Ready(Action::Text(text)) => format!("Type {text}"),
        Update::Ready(Action::Click {
            target: Target::Query(label),
            ..
        }) => format!("Click {}", crate::models::motor::shown(label)),
        Update::Ready(Action::Drag {
            to: Target::Query(label),
            ..
        }) => format!("Drag to {}", crate::models::motor::shown(label)),
        Update::SemanticAction {
            expected_effect, ..
        } if destructive(expected_effect) => expected_effect.clone(),
        Update::SemanticAction { intent, target, .. } => format!("{intent} {target}"),
        _ => crate::ui_copy::STATUS_REVIEWING.to_owned(),
    };
    detail.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn details(
    update: &Update,
    application: Option<String>,
) -> Arc<crate::overlay::ReviewDetails> {
    use crate::overlay::{ReviewAction, ReviewDetails};
    if application.is_some() {
        // Show the operation and its extent without echoing private input.
        let action = match update {
            Update::Ready(Action::Text(text)) => ReviewAction::Text {
                characters: text.chars().count(),
            },
            Update::SemanticAction { target, .. } => ReviewAction::Paste {
                characters: (!target.is_empty()).then(|| target.chars().count()),
            },
            Update::Ready(Action::Key { chord }) if chord.iter().all(|key| printable(key)) => {
                ReviewAction::Text {
                    characters: chord.len(),
                }
            }
            Update::Ready(Action::Key { chord }) => {
                let mut chord = chord.clone();
                for key in chord.iter_mut().take_while(|key| !command_modifier(key)) {
                    if printable(key) {
                        *key = "*".into();
                    }
                }
                ReviewAction::Key { chord }
            }
            _ => unreachable!("only protected entry can have an unknown focus"),
        };
        return Arc::new(ReviewDetails {
            action,
            target: None,
            application,
            display: None,
            effect: None,
        });
    }
    let target_text = |t: &Target| match t {
        Target::Query(q) => Some(crate::models::motor::shown(q)).filter(|s| !s.is_empty()),
        Target::Point(p) => Some(format!("{:.0}%, {:.0}%", p.x * 100., p.y * 100.)),
    };
    let d = match update {
        Update::StillExport => ReviewDetails {
            action: ReviewAction::StillExport,
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Block(block) => ReviewDetails {
            action: ReviewAction::Block {
                steps: block.steps().len(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Move { target }) => ReviewDetails {
            action: ReviewAction::Move,
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Click {
            target,
            button,
            count,
        }) => ReviewDetails {
            action: ReviewAction::Click {
                button: *button,
                count: *count,
            },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Drag { from, to }) => ReviewDetails {
            action: ReviewAction::Drag,
            target: target_text(from)
                .zip(target_text(to))
                .map(|(a, b)| format!("{a} -> {b}")),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Scroll { target, delta }) => ReviewDetails {
            action: ReviewAction::Scroll { delta: *delta },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Key { chord }) => ReviewDetails {
            action: ReviewAction::Key {
                chord: chord.clone(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Text(text)) => ReviewDetails {
            action: ReviewAction::Text {
                characters: text.chars().count(),
            },
            target: Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty()),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Wait(delay)) => ReviewDetails {
            action: ReviewAction::Wait {
                ms: delay.as_millis() as u64,
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            if super::plan::is_plan(intent)
                && let Ok(steps) = super::plan::parse(target)
            {
                return std::sync::Arc::new(ReviewDetails {
                    action: ReviewAction::Plan,
                    target: Some(super::plan::card(&steps)),
                    application: None,
                    display: None,
                    effect: None,
                });
            }
            if let Some(label) = super::files::label(intent) {
                return std::sync::Arc::new(ReviewDetails {
                    action: ReviewAction::File(label),
                    target: Some(super::files::short(target)),
                    application: None,
                    display: None,
                    effect: None,
                });
            }
            let action = match intent.to_ascii_lowercase().as_str() {
                "clipboard_paste" | "paste" => ReviewAction::Paste { characters: None },
                "launch_app" | "launch" => ReviewAction::LaunchApp,
                "open_url" => ReviewAction::OpenUrl,
                "focus_window" | "focus" => ReviewAction::FocusWindow,
                _ => ReviewAction::Click {
                    button: crate::desktop::MouseButton::Left,
                    count: 1,
                },
            };
            ReviewDetails {
                action,
                target: Some(target.trim().to_owned()).filter(|s| !s.is_empty()),
                application: None,
                display: None,
                effect: Some(expected_effect.trim().to_owned()).filter(|s| !s.is_empty()),
            }
        }
        _ => ReviewDetails {
            action: ReviewAction::Click {
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
            target: Some(summary(update)),
            application: None,
            display: None,
            effect: None,
        },
    };
    std::sync::Arc::new(d)
}

pub(super) fn on_display(
    action: &ResolvedAction,
    monitors: &[crate::desktop::MonitorInfo],
) -> bool {
    let inside = |(x, y)| {
        action.bounds.contains(x, y)
            && (monitors.is_empty() || monitors.iter().any(|m| m.bounds.contains(x, y)))
    };
    match action.step {
        ResolvedStep::Click { target, .. }
        | ResolvedStep::Scroll { target, .. }
        | ResolvedStep::Move(target) => inside(target.point),
        ResolvedStep::Drag { from, to } => inside(from.point) && inside(to.point),
        _ => true,
    }
}

fn display_scale(frame: &Observation, roi: Rect) -> Option<f64> {
    let right = roi.x.checked_add_unsigned(roi.width.checked_sub(1)?)?;
    let bottom = roi.y.checked_add_unsigned(roi.height.checked_sub(1)?)?;
    frame
        .monitors
        .iter()
        .find(|m| m.bounds.contains(roi.x, roi.y) && m.bounds.contains(right, bottom))
        .map(|m| m.scale_factor)
}

// FrameGate identifies a single stroke but doesn't expose its extent. Keep
// the two-pixel limit unless the whole stroke belongs to one native 2x display.
fn caret_fits(before: &Observation, after: &Observation, roi: Rect, allow_retina: bool) -> bool {
    let bounds = before.bounds;
    let native = allow_retina && before.frame.dimensions() == (bounds.width, bounds.height);
    if native && display_scale(before, roi) == Some(2.0) {
        return true;
    }
    let Some((x, y, width, height)) = crate::frame::frame_roi(before, roi) else {
        return false;
    };
    let (mut left, mut top, mut right, mut bottom) = (x + width, y + height, x, y);
    for row in y..y + height {
        for col in x..x + width {
            let a = before.frame.get_pixel(col, row);
            let b = after.frame.get_pixel(col, row);
            if (0..3).any(|c| a[c].abs_diff(b[c]) > 3) {
                left = left.min(col);
                top = top.min(row);
                right = right.max(col);
                bottom = row;
            }
        }
    }
    if right - left < 2 {
        return true;
    }
    let (Some(x), Some(y)) = (
        bounds.x.checked_add_unsigned(left),
        bounds.y.checked_add_unsigned(top),
    ) else {
        return false;
    };
    native
        && display_scale(
            before,
            Rect {
                x,
                y,
                width: right - left + 1,
                height: bottom - top + 1,
            },
        ) == Some(2.0)
}

// The human pointer can move independently of the target during confirmation.
pub(super) fn recheck(
    before: &Observation,
    after: &Observation,
    pin: &ResolvedAction,
) -> Result<(), ReviewRejection> {
    use crate::frame::{FrameGate, RoiComparison};
    if before.bounds != after.bounds
        || before.bounds != pin.bounds
        || before.monitors != after.monitors
        || before.frame.dimensions() != after.frame.dimensions()
        || !on_display(pin, &after.monitors)
    {
        return Err(ReviewRejection::DisplayChanged);
    }
    if before.active_window != after.active_window {
        return Err(ReviewRejection::FocusChanged);
    }
    // A passive sample or a collapsed raster cannot establish the reviewed
    // location, even if both buffers are byte-for-byte equal.
    let (width, height) = before.frame.dimensions();
    if pin.observation_id != before.observation_id
        || before.observation_id == 0
        || after.observation_id == 0
        || width < before.bounds.width.min(2)
        || height < before.bounds.height.min(2)
    {
        return Err(ReviewRejection::EvidenceUnavailable);
    }
    if before.frame == after.frame {
        return Ok(());
    }
    // A stroke over a pin could be a changed glyph. Check each endpoint
    // independently, even when its box coincides with the focused window.
    let frames = FrameGate::default();
    let check_target = |target: ResolvedTarget| {
        let roi = target
            .bounds
            .or_else(|| motion::target_roi(before.bounds, target, None))
            .ok_or(ReviewRejection::EvidenceUnavailable)?;
        match frames.compare_roi(before, after, roi) {
            RoiComparison::Unchanged => Ok(()),
            RoiComparison::Inconclusive => Err(ReviewRejection::EvidenceUnavailable),
            _ => Err(ReviewRejection::TargetChanged),
        }
    };
    let allow_retina = match &pin.step {
        ResolvedStep::Move(target)
        | ResolvedStep::Click { target, .. }
        | ResolvedStep::Scroll { target, .. } => {
            check_target(*target)?;
            true
        }
        ResolvedStep::Drag { from, to } => {
            check_target(*from)?;
            check_target(*to)?;
            true
        }
        // Without a spatial pin, the wider caret exception is specific to
        // plain Enter. It must not extend to destructive key combinations.
        ResolvedStep::Key { chord } => matches!(chord.as_slice(), [key]
            if matches!(key.to_ascii_lowercase().as_str(), "enter" | "return" | "kp_enter")),
        _ => false,
    };
    // Quartz projects a spanning window using one display's scale, which
    // can omit content on the far side. Use the full capture when uncertain.
    // Fork: a top-level window's outermost pixels belong to the compositor. A
    // thin border and rounded corners show whatever lies behind the window, so
    // a repaint there is not a change to the confirmed content (#149).
    let window = before
        .active_window
        .as_ref()
        .and_then(|w| w.bounds)
        .and_then(window_interior);
    let visible = window
        .and_then(|r| {
            // GDI captures exact pixels, so an off-screen part is just absent.
            if cfg!(windows) {
                clip_to_capture(r, before.bounds)
            } else {
                Some(r)
            }
        })
        .filter(|r| {
            display_scale(before, *r).is_some() && crate::frame::frame_roi(before, *r).is_some()
        });
    let masked;
    let (roi, after) = match (visible, window) {
        (Some(visible), Some(window)) => {
            masked = without_corners(before, after, window);
            (visible, &masked)
        }
        _ => (before.bounds, after),
    };
    match frames.compare_roi(before, after, roi) {
        RoiComparison::Unchanged => Ok(()),
        RoiComparison::CursorFlickerOnly if caret_fits(before, after, roi, allow_retina) => Ok(()),
        RoiComparison::Inconclusive => Err(ReviewRejection::EvidenceUnavailable),
        _ => Err(ReviewRejection::TargetChanged),
    }
}

/// Compositor border drawn over the edge of a top-level window, in physical pixels.
const WINDOW_BORDER: u32 = 1;
/// Largest rounded-corner radius of a top-level window, in logical pixels.
const WINDOW_CORNER: f64 = 8.0;

fn window_interior(bounds: Rect) -> Option<Rect> {
    let inset = WINDOW_BORDER;
    (bounds.width > 2 * inset && bounds.height > 2 * inset).then(|| Rect {
        x: bounds.x + inset as i32,
        y: bounds.y + inset as i32,
        width: bounds.width - 2 * inset,
        height: bounds.height - 2 * inset,
    })
}

fn corner_radius(obs: &Observation, window: Rect) -> u32 {
    let scale = obs
        .monitors
        .iter()
        .find(|m| m.bounds.contains(window.x, window.y))
        .map_or(1.0, |m| m.scale_factor);
    // The border inset already covers one pixel of the curve.
    ((WINDOW_CORNER * scale).ceil() as u32).saturating_sub(WINDOW_BORDER)
}

fn window_corners(interior: Rect, radius: u32) -> Vec<Rect> {
    let r = radius.min(interior.width / 2).min(interior.height / 2);
    if r == 0 {
        return Vec::new();
    }
    let right = interior.x + (interior.width - r) as i32;
    let bottom = interior.y + (interior.height - r) as i32;
    [
        (interior.x, interior.y),
        (right, interior.y),
        (interior.x, bottom),
        (right, bottom),
    ]
    .into_iter()
    .map(|(x, y)| Rect {
        x,
        y,
        width: r,
        height: r,
    })
    .collect()
}

/// `after` with the window's rounded corners as they were in `before`.
fn without_corners(before: &Observation, after: &Observation, window: Rect) -> Observation {
    let mut after = after.clone();
    let frame = Arc::make_mut(&mut after.frame);
    for (x, y, width, height) in window_corners(window, corner_radius(before, window))
        .into_iter()
        .filter_map(|corner| clip_to_capture(corner, before.bounds))
        .filter_map(|corner| crate::frame::frame_roi(before, corner))
    {
        for row in y..y + height {
            for col in x..x + width {
                frame.put_pixel(col, row, *before.frame.get_pixel(col, row));
            }
        }
    }
    after
}

fn clip_to_capture(roi: Rect, capture: Rect) -> Option<Rect> {
    let x = roi.x.max(capture.x);
    let y = roi.y.max(capture.y);
    let right = |r: Rect| i64::from(r.x) + i64::from(r.width);
    let bottom = |r: Rect| i64::from(r.y) + i64::from(r.height);
    let width = right(roi).min(right(capture)) - i64::from(x);
    let height = bottom(roi).min(bottom(capture)) - i64::from(y);
    (width > 0 && height > 0).then_some(Rect {
        x,
        y,
        width: width as u32,
        height: height as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs_with(frame: image::RgbaImage) -> Observation {
        Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: frame.width(),
                height: frame.height(),
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    #[test]
    fn recheck_ignores_isolated_vertical_caret_blink_but_blocks_other_edits() {
        let base = image::RgbaImage::from_pixel(64, 48, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());

        let pin = ResolvedAction {
            observation_id: before.observation_id,
            bounds: before.bounds,
            step: ResolvedStep::Text("x".into()),
        };
        let mut caret = base.clone();
        for y in 10..26 {
            caret.put_pixel(20, y, image::Rgba([240, 240, 240, 255]));
        }
        assert_eq!(recheck(&before, &obs_with(caret), &pin), Ok(()));

        let mut dot = base.clone();
        dot.put_pixel(20, 10, image::Rgba([240, 240, 240, 255]));
        assert!(matches!(
            recheck(&before, &obs_with(dot), &pin),
            Err(ReviewRejection::TargetChanged)
        ));

        let mut wide = base;
        for y in 10..26 {
            for x in 20..23 {
                wide.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        assert!(matches!(
            recheck(&before, &obs_with(wide), &pin),
            Err(ReviewRejection::TargetChanged)
        ));
    }

    const WINDOW: Rect = Rect {
        x: 16,
        y: 8,
        width: 32,
        height: 32,
    };

    fn focused(bounds: Rect) -> Observation {
        let mut obs = obs_with(image::RgbaImage::new(64, 48));
        obs.active_window = Some(crate::desktop::WindowInfo {
            id: "window".into(),
            title: "Test".into(),
            app: None,
            editable: None,
            bounds: Some(bounds),
        });
        obs.monitors = screen(obs.bounds, 1.0);
        obs
    }

    fn changed(before: &Observation, x: u32, y: u32, width: u32, height: u32) -> Observation {
        let mut after = before.clone();
        let frame = Arc::make_mut(&mut after.frame);
        for row in y..y + height {
            for col in x..x + width {
                frame.put_pixel(col, row, image::Rgba([240, 240, 240, 255]));
            }
        }
        after
    }

    /// Typing has no pinned target, so only the window is compared.
    fn check(before: &Observation, after: &Observation) -> Result<(), ReviewRejection> {
        let pin = ResolvedAction {
            observation_id: before.observation_id,
            bounds: before.bounds,
            step: ResolvedStep::Text("x".into()),
        };
        recheck(before, after, &pin)
    }

    fn click_on(before: &Observation, bounds: Rect) -> ResolvedAction {
        ResolvedAction {
            observation_id: before.observation_id,
            bounds: before.bounds,
            step: ResolvedStep::Click {
                target: HudTarget {
                    point: (bounds.x + 1, bounds.y + 1),
                    bounds: Some(bounds),
                },
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
        }
    }

    fn screen(bounds: Rect, scale_factor: f64) -> Vec<crate::desktop::MonitorInfo> {
        vec![crate::desktop::MonitorInfo {
            id: "m".into(),
            bounds,
            work_area: None,
            scale_factor,
            primary: true,
        }]
    }

    fn assert_drift(result: Result<(), ReviewRejection>) {
        assert_eq!(result, Err(ReviewRejection::TargetChanged));
    }

    #[test]
    fn recheck_ignores_video_and_clock_outside_the_window() {
        let before = focused(WINDOW);
        let after = changed(&changed(&before, 0, 0, 12, 24), 56, 44, 8, 4);
        assert_eq!(check(&before, &after), Ok(()));
    }

    #[test]
    fn recheck_blocks_an_edit_inside_the_window() {
        let before = focused(WINDOW);
        assert_drift(check(&before, &changed(&before, 32, 24, 1, 1)));
    }

    #[test]
    fn recheck_ignores_the_backdrop_through_the_window_border() {
        // #149: the translucent top border showed a repaint behind the window.
        let before = focused(WINDOW);
        let after = changed(&before, 30, 8, 3, 1);
        assert_eq!(check(&before, &after), Ok(()));
        let after = changed(&before, 47, 20, 1, 3);
        assert_eq!(check(&before, &after), Ok(()));
    }

    #[test]
    fn recheck_ignores_the_backdrop_in_rounded_corners_only() {
        let before = focused(WINDOW);
        // Corner squares of the interior (17, 9, 30, 30) with radius 7.
        for (x, y) in [(17, 9), (40, 9), (17, 32), (40, 32)] {
            let after = changed(&before, x, y, 7, 7);
            assert_eq!(check(&before, &after), Ok(()));
        }
        assert_drift(check(&before, &changed(&before, 24, 9, 1, 1)));
        assert_drift(check(&before, &changed(&before, 17, 16, 1, 1)));
    }

    #[test]
    fn recheck_still_guards_a_pinned_target_in_a_window_corner() {
        let before = focused(WINDOW);
        let target = Rect {
            x: 17,
            y: 9,
            width: 4,
            height: 4,
        };
        let after = changed(&before, 18, 10, 1, 1);
        assert_drift(recheck(&before, &after, &click_on(&before, target)));
        assert_eq!(check(&before, &after), Ok(()));
    }

    #[test]
    fn recheck_scales_the_corner_radius_with_the_window_monitor() {
        let mut before = focused(WINDOW);
        before.monitors = screen(before.bounds, 1.5);
        // ceil(8 * 1.5) - 1 = 11 pixels from the interior corner.
        assert_eq!(check(&before, &changed(&before, 27, 19, 1, 1)), Ok(()));
        assert_drift(check(&before, &changed(&before, 28, 20, 1, 1)));
    }

    #[test]
    fn recheck_allows_a_caret_inside_the_window() {
        let before = focused(WINDOW);
        let after = changed(&changed(&before, 20, 10, 2, 16), 0, 0, 12, 24);
        assert_eq!(check(&before, &after), Ok(()));
    }

    #[test]
    fn recheck_uses_the_whole_frame_without_window_bounds() {
        let mut before = focused(WINDOW);
        before.active_window.as_mut().unwrap().bounds = None;
        assert_drift(check(&before, &changed(&before, 0, 0, 1, 1)));
        before.active_window = None;
        assert_drift(check(&before, &changed(&before, 0, 0, 1, 1)));
    }

    #[test]
    fn recheck_maps_window_into_a_reduced_capture_with_a_desktop_offset() {
        let mut before = focused(Rect {
            x: -84,
            y: 66,
            ..WINDOW
        });
        before.bounds = Rect {
            x: -100,
            y: 50,
            width: 127,
            height: 95,
        };
        before.monitors = screen(before.bounds, 1.0);
        // At half scale the window spans (8, 8) to (24, 24); its center counts,
        // its compositor border does not.
        assert_drift(check(&before, &changed(&before, 16, 16, 1, 1)));
        assert_eq!(check(&before, &changed(&before, 8, 8, 1, 1)), Ok(()));
        assert_eq!(check(&before, &changed(&before, 25, 24, 1, 1)), Ok(()));
    }

    #[test]
    fn recheck_clips_a_partially_visible_window() {
        let before = focused(Rect {
            x: -8,
            y: 32,
            ..WINDOW
        });
        assert_drift(check(&before, &changed(&before, 0, 47, 1, 1)));
        assert_eq!(check(&before, &changed(&before, 24, 47, 1, 1)), Ok(()));
    }

    #[test]
    fn recheck_includes_the_pinned_target_outside_the_window() {
        let before = focused(WINDOW);
        let pin = ResolvedAction {
            observation_id: before.observation_id,
            bounds: before.bounds,
            step: ResolvedStep::Click {
                target: HudTarget {
                    point: (57, 14),
                    bounds: Some(Rect {
                        x: 54,
                        y: 10,
                        width: 6,
                        height: 8,
                    }),
                },
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
        };
        assert_drift(recheck(&before, &changed(&before, 57, 14, 1, 1), &pin));
        assert_eq!(
            recheck(&before, &changed(&before, 50, 14, 1, 1), &pin),
            Ok(())
        );
    }

    #[test]
    fn progress_counts_a_dot_edit_but_not_a_caret_blink() {
        // The progress guard trusts compare_roi: a 4x4 dot appearing is real
        // progress, a blinking caret is not, and a disconnected glyph edit
        // (dot over stem, like a typed i) is progress too.
        let base = image::RgbaImage::from_pixel(200, 200, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());
        let paint = |blocks: &[(u32, u32, u32, u32)]| {
            let mut frame = base.clone();
            for &(x, y, w, h) in blocks {
                for row in y..y + h {
                    for col in x..x + w {
                        frame.put_pixel(col, row, image::Rgba([240, 240, 240, 255]));
                    }
                }
            }
            obs_with(frame)
        };
        assert!(progressed(&before, &paint(&[(50, 40, 4, 4)])));
        assert!(progressed(
            &before,
            &paint(&[(50, 40, 2, 2), (50, 44, 2, 10)])
        ));
        assert!(!progressed(&before, &paint(&[(50, 40, 2, 16)])));
    }

    fn click(x: f64, y: f64, button: MouseButton, count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y }),
            button,
            count,
        })
    }

    #[test]
    fn neighboring_point_clicks_keep_the_streak_even_after_a_block() {
        let mut guard = RepeatGuard::default();
        for step in 0..5 {
            let offset = f64::from(step) * 0.004;
            let update = click(0.25 + offset, 0.5 - offset, MouseButton::Left, 1);
            assert_eq!(guard.blocks(&update), step >= 3);
        }

        let mut boundary = RepeatGuard::default();
        for step in 0..4 {
            let x = if step < 3 { 0.25 } else { 0.258 };
            assert_eq!(
                boundary.blocks(&click(x, 0.5, MouseButton::Left, 1)),
                step == 3
            );
        }
    }

    #[test]
    fn either_axis_button_or_count_can_break_a_point_click_streak() {
        let original = click(0.25, 0.5, MouseButton::Left, 1);
        for different in [
            click(0.259, 0.5, MouseButton::Left, 1),
            click(0.25, 0.509, MouseButton::Left, 1),
            click(0.25, 0.5, MouseButton::Right, 1),
            click(0.25, 0.5, MouseButton::Left, 2),
        ] {
            let mut guard = RepeatGuard::default();
            for _ in 0..3 {
                assert!(!guard.blocks(&original));
            }
            assert!(!guard.blocks(&different));
            assert!(!guard.blocks(&original));
        }
    }
}
