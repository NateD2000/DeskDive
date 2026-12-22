//! Fork (O3): "undo last 3" in the bar. File actions are reversed here, never
//! over another file. Typing and clicks go back to the model as a request, since
//! a blind Ctrl+Z could land in the wrong window; the usual Confirms apply.
//! Kept in memory only, so it is gone when DeskDive closes.
use std::{fs, path::Path, sync::Mutex, time::SystemTime};

use super::files::{self, FileStep};

const KEEP: usize = 20;

static LEDGER: Mutex<Option<Vec<Entry>>> = Mutex::new(None);

type Stamp = (u64, SystemTime);

#[derive(Debug)]
enum Entry {
    /// A file step, and what a copy looked like when it was made.
    File(FileStep, Option<Stamp>),
    Screen(String),
}

pub fn enable(on: bool) {
    *LEDGER.lock().unwrap() = on.then(Vec::new);
}

pub(super) fn enabled() -> bool {
    LEDGER.lock().unwrap().is_some()
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.is_file().then_some(())?;
    Some((meta.len(), meta.modified().ok()?))
}

fn push(entry: Entry) {
    if let Some(ledger) = LEDGER.lock().unwrap().as_mut() {
        ledger.push(entry);
        if ledger.len() > KEEP {
            ledger.remove(0);
        }
    }
}

pub(super) fn file_done(step: FileStep) {
    let stamp = match &step {
        FileStep::Copy(_, to) => stamp(to),
        _ => None,
    };
    push(Entry::File(step, stamp));
}

pub(super) fn screen_done(name: &str) {
    // Undoing an undo would bring the step back.
    if name != "key: ctrl+z" {
        push(Entry::Screen(name.to_owned()));
    }
}

/// How many steps "undo", "undo that" or "undo the last 3 steps" means.
fn count(text: &str) -> Option<usize> {
    let text = text.trim().trim_end_matches(['.', '!']).to_lowercase();
    let mut words: Vec<_> = text.split_whitespace().collect();
    if words.first() != Some(&"undo") {
        return None;
    }
    words.retain(|w| !matches!(*w, "undo" | "the" | "last" | "step" | "steps" | "that"));
    let n = match words.as_slice() {
        [] | ["one"] => 1,
        ["two"] => 2,
        ["three"] => 3,
        [n] => n.parse().ok()?,
        _ => return None,
    };
    (1..=KEEP).contains(&n).then_some(n)
}

/// What was undone here, and what the model has to undo on the screen.
#[derive(Debug, Default)]
pub(super) struct Undone {
    pub say: Option<String>,
    pub request: Option<String>,
}

/// None when `text` is not an undo, or there is nothing to undo.
pub(super) fn act(text: &str) -> Option<Undone> {
    let n = count(text)?;
    let steps = {
        let mut ledger = LEDGER.lock().unwrap();
        let ledger = ledger.as_mut().filter(|l| !l.is_empty())?;
        ledger.split_off(ledger.len().saturating_sub(n))
    };
    let (mut say, mut screen) = (Vec::new(), Vec::new());
    for step in steps.iter().rev() {
        match step {
            Entry::File(step, stamp) => {
                say.push(reverse(step, *stamp).unwrap_or_else(|why| format!("Not undone: {why}.")));
            }
            Entry::Screen(name) => screen.push(format!("{}. {name}", screen.len() + 1)),
        }
    }
    Some(Undone {
        say: (!say.is_empty()).then(|| say.join(" ")),
        request: (!screen.is_empty()).then(|| {
            format!(
                "Undo these steps you did earlier, newest first: {}. Use the app's own undo in \
                 the window where each one happened, and look at the screen after each. If a step \
                 can't be undone, or that window is not there, leave it and tell me.",
                screen.join("  ")
            )
        }),
    })
}

fn reverse(step: &FileStep, made: Option<Stamp>) -> Result<String, String> {
    let name = |path: &Path| {
        let name = path.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    };
    match step {
        FileStep::Move(from, to) => files::transfer(to, from, true)
            .map(|()| format!("Moved {} back.", name(from)))
            .map_err(|e| format!("{} could not go back ({e})", name(to))),
        // Only while the original is still there, so nothing can be lost.
        FileStep::Copy(from, to) => {
            if made.is_none() || stamp(to) != made || stamp(from) != made {
                return Err(format!("{} or its original has changed", name(to)));
            }
            fs::remove_file(to)
                .map(|()| format!("Removed the copy {}.", name(to)))
                .map_err(|e| format!("{} could not be removed ({e})", name(to)))
        }
        // Fails when something is inside.
        FileStep::MakeFolder(path) => fs::remove_dir(path)
            .map(|()| format!("Removed the folder {}.", name(path)))
            .map_err(|e| format!("the folder {} could not be removed ({e})", name(path))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_undo_is_handled_here() {
        for (text, n) in [
            ("undo", 1),
            ("Undo that.", 1),
            ("undo last 3", 3),
            ("Undo the last two steps", 2),
        ] {
            assert_eq!(count(text), Some(n), "{text}");
        }
        for text in [
            "undo the bold text",
            "undo 0",
            "undo last 21",
            "please undo",
            "",
        ] {
            assert_eq!(count(text), None, "{text}");
        }
    }

    // One test for the ledger, because it is shared by the whole program.
    #[test]
    fn undo_is_newest_first_and_never_loses_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let run = |step: FileStep| {
            step.run().unwrap();
            file_done(step);
        };
        enable(true);
        assert!(act("undo").is_none(), "nothing yet");
        fs::write(at("a"), "a").unwrap();
        run(FileStep::Copy(at("a"), at("copy")));
        run(FileStep::Copy(at("a"), at("edited")));
        run(FileStep::Move(at("a"), at("b")));
        screen_done("type: hello");
        screen_done("key: ctrl+z");
        fs::write(at("edited"), "my work").unwrap();

        let done = act("undo last 2").unwrap();
        assert_eq!(done.say.unwrap(), "Moved a back.");
        assert!(done.request.unwrap().contains(": 1. type: hello. Use"));
        assert!(at("a").exists() && !at("b").exists());

        let done = act("undo last 5").unwrap();
        let say = done.say.unwrap();
        assert!(say.starts_with("Not undone: edited"), "{say}");
        assert!(say.ends_with("Removed the copy copy."), "{say}");
        assert!(done.request.is_none());
        assert_eq!(fs::read_to_string(at("edited")).unwrap(), "my work");
        assert!(!at("copy").exists() && at("a").exists());

        run(FileStep::Move(at("a"), at("b")));
        fs::write(at("a"), "new").unwrap();
        let say = act("undo").unwrap().say.unwrap();
        assert!(say.starts_with("Not undone"), "{say}");
        assert_eq!(fs::read_to_string(at("a")).unwrap(), "new");
        assert!(at("b").exists());
        enable(false);
    }
}
