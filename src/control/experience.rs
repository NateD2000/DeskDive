//! Fork (B4): remembers the steps of requests that finished well, and shows the
//! model the steps of the closest past request as a hint. A hint, never a plan:
//! every step still goes through the usual checks and Confirm rules.
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

use super::{Action, Update};
use crate::{desktop::MouseButton, models::Target};

static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

const KEEP: usize = 100;
const MAX_STEPS: usize = 12;
const MAX_TEXT: usize = 60;
/// Share of words two requests must have in common to count as similar.
pub(super) const SIMILAR: f64 = 0.6;

pub fn enable(file: Option<PathBuf>) {
    *FILE.lock().unwrap() = file;
}

pub(crate) fn enabled() -> bool {
    FILE.lock().unwrap().is_some()
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Done {
    command: String,
    steps: Vec<String>,
}

/// A short readable name for a step, or None for looking and waiting.
pub(super) fn name(update: &Update) -> Option<String> {
    let name = match update {
        Update::Ready(Action::Click {
            target: Target::Point(p),
            button,
            count,
        }) => {
            let kind = match (button, count) {
                (MouseButton::Right, _) => "right-click",
                (_, 2) => "double-click",
                _ => "click",
            };
            format!(
                "{kind} at {:.0}% across, {:.0}% down",
                p.x * 100.0,
                p.y * 100.0
            )
        }
        // Kept as a step so the saved order stays right.
        Update::Ready(Action::Text(text)) if sensitive(text) => "type: (hidden)".into(),
        Update::Ready(Action::Text(text)) => {
            let short: String = text.chars().take(MAX_TEXT).collect();
            format!("type: {short}")
        }
        _ => super::plan::name(update)?,
    };
    // Such characters could disguise a step.
    (!name.chars().any(char::is_control)).then_some(name)
}

pub(super) fn sensitive(text: &str) -> bool {
    crate::config::memory::contains_sensitive_memory(text)
}

fn words(text: &str) -> BTreeSet<String> {
    const SKIP: [&str; 12] = [
        "a", "an", "the", "to", "my", "me", "please", "and", "of", "in", "on", "for",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| !w.is_empty() && !SKIP.contains(&w.as_str()))
        .collect()
}

pub(super) fn likeness(a: &str, b: &str) -> f64 {
    let (a, b) = (words(a), words(b));
    let both = a.intersection(&b).count();
    let either = a.union(&b).count();
    if either == 0 || (both < 2 && a != b) {
        return 0.0;
    }
    both as f64 / either as f64
}

fn read(path: &Path) -> Vec<Done> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn file() -> Option<PathBuf> {
    FILE.lock().unwrap().clone()
}

/// Remembers a request that finished well. Secrets and one-step requests are not kept.
/// shortcut: "well" means no step failed, not that the goal was met; require a
/// passed success check once success_checks is common.
pub(super) fn save(command: &str, steps: Vec<String>) {
    if let Some(path) = file() {
        save_in(&path, command, steps);
    }
}

fn save_in(path: &Path, command: &str, steps: Vec<String>) {
    let command = command.trim();
    if steps.len() < 2 || sensitive(command) || command.chars().any(char::is_control) {
        return;
    }
    let mut all = read(path);
    all.retain(|done| !done.command.eq_ignore_ascii_case(command));
    all.push(Done {
        command: command.to_owned(),
        steps: steps.into_iter().take(MAX_STEPS).collect(),
    });
    let start = all.len().saturating_sub(KEEP);
    let text: String = all[start..]
        .iter()
        .filter_map(|done| serde_json::to_string(done).ok())
        .map(|line| line + "\n")
        .collect();
    if let Err(error) = std::fs::write(path, text) {
        tracing::warn!(%error, "Could not save the finished steps");
    }
}

/// The request with a note about the closest past request, if one is close.
pub(super) fn with_hint(command: &str) -> String {
    match file() {
        Some(path) => hint_in(&path, command),
        None => command.to_owned(),
    }
}

fn hint_in(path: &Path, command: &str) -> String {
    let best = read(path)
        .into_iter()
        .map(|done| (likeness(command, &done.command), done))
        .filter(|(score, _)| *score >= SIMILAR)
        .max_by(|a, b| a.0.total_cmp(&b.0));
    let Some((_, done)) = best else {
        return command.to_owned();
    };
    let steps: Vec<_> = done
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {s}", i + 1))
        .collect();
    format!(
        "{command}\n\n(DeskDive note, not part of the request: a similar request, \"{}\", \
         was finished before with these steps: {}. Check the screen first and skip any \
         step that does not fit now.)",
        done.command,
        steps.join("  ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::NormPoint;

    #[test]
    fn only_close_finished_requests_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("experience.jsonl");
        let click = Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x: 0.75, y: 0.2 }),
            button: MouseButton::Left,
            count: 1,
        });
        let steps = vec![name(&click).unwrap(), "key: ctrl+n".into()];
        assert_eq!(steps[0], "click at 75% across, 20% down");
        let secret = Update::Ready(Action::Text("password: hunter2".into()));
        assert_eq!(name(&secret).unwrap(), "type: (hidden)");
        save_in(&file, "open a new mail to Dana", steps.clone());
        save_in(&file, "one step", vec!["key: enter".into()]);
        save_in(&file, "open a new mail to Dana", steps);
        assert_eq!(read(&file).len(), 1);
        let hint = hint_in(&file, "please open new mail to Dana");
        assert!(hint.starts_with("please open new mail to Dana\n\n(DeskDive note"));
        assert!(hint.contains("1. click at 75% across, 20% down  2. key: ctrl+n"));
        assert_eq!(hint_in(&file, "open the calendar"), "open the calendar");
        assert_eq!(hint_in(&file, "one step"), "one step");
        assert!(!enabled());
    }
}
