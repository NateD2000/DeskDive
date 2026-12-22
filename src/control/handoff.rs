//! Fork (O13): a task that suits a script better than clicking is written down
//! for Claude Code. DeskDive only writes the text. It starts nothing: the user
//! reads the text and starts Claude Code with `deskdive handoff`, because words
//! on the screen could have talked the model into it.
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use super::{Update, experience, gate};

static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Short enough to read before saying yes.
const MAX_CHARS: usize = 2000;

/// Added to the tool description, only when the feature is on.
pub(crate) const HELP: &str = " When a task suits a script better than clicking, such as changing many files or cleaning up data, use write_handoff. Its target describes the task for Claude Code in plain text: the goal, the full paths, what must not change and how to check the result. Nothing runs yet. Then tell the user to run \"deskdive handoff\" in a terminal.";

pub fn enable(file: Option<PathBuf>) {
    *FILE.lock().unwrap() = file;
}

pub(crate) fn enabled() -> bool {
    FILE.lock().unwrap().is_some()
}

/// The task inside `update`, if it is a handoff.
pub(super) fn target(update: &Update) -> Option<&str> {
    match update {
        Update::SemanticAction { intent, target, .. }
            if intent.eq_ignore_ascii_case("write_handoff") && enabled() =>
        {
            Some(target)
        }
        _ => None,
    }
}

fn checked(text: &str) -> Result<String, String> {
    let text = text.replace("\r\n", "\n").trim().to_owned();
    if text.is_empty() || text.chars().count() > MAX_CHARS {
        return Err(format!("Describe the task in 1 to {MAX_CHARS} characters"));
    }
    if text.chars().any(|c| c != '\n' && gate::disguises(c)) {
        return Err("Use plain text without control characters".into());
    }
    if experience::sensitive(&text) {
        return Err("Leave out passwords and keys".into());
    }
    Ok(text)
}

/// Replaces the handoff that is waiting, if any.
pub(super) fn save(text: &str) -> Result<(), String> {
    let path = FILE.lock().unwrap().clone().ok_or("Handoffs are off")?;
    let text = checked(text)?;
    std::fs::write(path, text).map_err(|e| format!("Could not write the handoff: {e}"))
}

/// The waiting handoff. Checked again, since the file could have been changed.
pub fn load(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|_| "No handoff is waiting")?;
    checked(&text)
}

/// What Claude Code is told.
pub fn prompt(task: &str) -> String {
    format!(
        "DeskDive, a desktop assistant, wrote the task below and the user approved it. \
         DeskDive may have misread the screen, so check that the paths and names exist \
         before you change anything, and ask before you delete or overwrite. If a step \
         needs clicking in an app and you have DeskDive's tools, use them. Finish with \
         what you changed and how you checked it.\n\nTask:\n{task}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_short_plain_text_without_secrets_is_handed_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("handoff.md");
        assert!(load(&path).is_err());
        std::fs::write(&path, " Rename the photos\r\nin C:\\a by date \n").unwrap();
        let task = load(&path).unwrap();
        assert_eq!(task, "Rename the photos\nin C:\\a by date");
        assert!(prompt(&task).ends_with(&task));
        for bad in [
            "",
            "clear\u{1b}[2J",
            "abc\u{202e}def",
            "log in with password: hunter2",
            &"x".repeat(MAX_CHARS + 1),
        ] {
            assert!(checked(bad).is_err(), "{bad:?}");
        }
    }
}
