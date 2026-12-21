//! Fork (O11): "done" checked by the computer instead of the model's opinion.
//! Read-only, so it never asks for a Confirm. Recipes will use the same checks.
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use super::{ControlError, Update, files, work::Work};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Saving and window changes take a moment.
const PATIENCE: Duration = Duration::from_secs(5);

/// Added to the tool description, only when the feature is on.
pub(crate) const HELP: &str = " Before you say a task is done, prove it with check_result when one of these fits: target \"file: C:\\full\\path.ext\" (a file inside the home folder exists), \"window: <words in a window title>\" or \"text: <words visible in the active window>\". It changes nothing. If it fails, tell the user it failed.";

pub fn enable(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The check inside `update`, if it is one.
pub(super) fn target(update: &Update) -> Option<&str> {
    match update {
        Update::SemanticAction { intent, target, .. }
            if enabled() && intent.eq_ignore_ascii_case("check_result") =>
        {
            Some(target)
        }
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Check {
    File(String),
    Window(String),
    Text(String),
}

fn squash(text: &str) -> String {
    let words: Vec<_> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

pub(super) fn parse(target: &str) -> Result<Check, String> {
    const USE: &str = "Use \"file: path\", \"window: title words\" or \"text: words\"";
    let (kind, rest) = target.split_once(':').ok_or(USE)?;
    if squash(rest).is_empty() {
        return Err(USE.into());
    }
    match kind.trim().to_ascii_lowercase().as_str() {
        "file" => Ok(Check::File(rest.trim().into())),
        "window" => Ok(Check::Window(squash(rest))),
        "text" => Ok(Check::Text(squash(rest))),
        _ => Err(USE.into()),
    }
}

impl Work {
    /// `Ok` says what proved it, `Err` what was missing.
    pub(super) async fn check(
        &mut self,
        check: &Check,
    ) -> Result<Result<String, String>, ControlError> {
        let until = tokio::time::Instant::now() + PATIENCE;
        loop {
            let result = self.look(check).await?;
            if result.is_ok() || tokio::time::Instant::now() >= until {
                return Ok(result);
            }
            self.wait(async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok::<_, ControlError>(())
            })
            .await?;
        }
    }

    async fn look(&mut self, check: &Check) -> Result<Result<String, String>, ControlError> {
        Ok(match check {
            // The age matters: an old file does not prove this task made it.
            Check::File(path) => files::age(path).map(|age| match age {
                Some(age) => format!("The file exists, last changed {} s ago", age.as_secs()),
                None => "The file exists".into(),
            }),
            Check::Window(words) => {
                let listed = self.wait(self.desktop.list_windows()).await?;
                let titles: Vec<String> = match listed {
                    Some(windows) => windows.into_iter().map(|w| w.title).collect(),
                    None => {
                        let frame = self.capture(self.capture_request.clone()).await?;
                        frame.active_window.into_iter().map(|w| w.title).collect()
                    }
                };
                if titles.iter().any(|title| squash(title).contains(words)) {
                    Ok("A window with that title is open".into())
                } else {
                    Err("No open window has that title".into())
                }
            }
            Check::Text(words) => {
                let frame = self.capture(self.capture_request.clone()).await?;
                let window = frame.active_window.as_ref().and_then(|w| w.bounds);
                let seen = tokio::task::spawn_blocking(move || {
                    let mut names = crate::uia::foreground_controls(frame.bounds);
                    names.extend(crate::ocr::read(&frame.frame, frame.bounds, window));
                    names
                })
                .await
                .unwrap_or_default();
                if seen.iter().any(|c| squash(&c.name).contains(words)) {
                    Ok("That text is in the active window".into())
                } else {
                    Err("That text is not in the active window".into())
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_parse_or_say_how() {
        assert_eq!(
            parse(r"file: C:\a b.txt"),
            Ok(Check::File(r"C:\a b.txt".into()))
        );
        assert_eq!(
            parse("Window:  Expense   Saved "),
            Ok(Check::Window("expense saved".into()))
        );
        assert_eq!(parse("text: a: b"), Ok(Check::Text("a: b".into())));
        for bad in ["saved", "window: ", "delete: x"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
