//! Fork (O1): one Confirm for a short plan. The approval covers exactly the
//! steps on the card, once each and in order. The comparison is plain text, not
//! a model's judgment. Anything on the mandatory review list still asks.
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use super::{Action, Update};
use crate::{
    desktop::MouseButton,
    models::{Target, motor::is_explicit_query},
};

static ENABLED: AtomicBool = AtomicBool::new(false);

const MAX_STEPS: usize = 8;
/// Every approved step must be readable on the card.
const MAX_CHARS: usize = 400;
const LIFETIME: Duration = Duration::from_secs(300);

/// Added to the tool description, only when the feature is on.
pub(crate) const HELP: &str = " Before a task of 2 to 8 predictable steps, use propose_plan to ask for one approval. Its target has one step per line: \"click: <control name>\", \"type: <text>\", \"key: Ctrl+L\", \"open_url: <url>\", \"launch_app: <name>\" or \"focus_window: <title>\". Then run exactly those steps in order, clicking by query only. A different step ends the approval.";

pub fn enable(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub(crate) fn is_plan(intent: &str) -> bool {
    enabled() && intent.eq_ignore_ascii_case("propose_plan")
}

/// The steps as shown and compared, such as "click: Save".
pub(super) fn parse(target: &str) -> Result<Vec<String>, String> {
    let steps = target
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (verb, rest) = line.split_once(':').ok_or("Expected \"action: target\"")?;
            let (verb, rest) = (verb.trim().to_ascii_lowercase(), rest.trim());
            // Such characters could disguise a step on the card.
            let odd = rest.chars().any(|c| {
                c.is_control()
                    || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
            });
            if rest.is_empty() || odd {
                return Err("Each step needs a plain target");
            }
            match verb.as_str() {
                "click" if is_explicit_query(rest) => Err("Click by control name, not position"),
                "click" | "type" | "open_url" | "launch_app" | "focus_window" => {
                    Ok(format!("{verb}: {rest}"))
                }
                "key" => Ok(key(rest.split('+'))),
                _ => Err("Use click, type, key, open_url, launch_app or focus_window"),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !(2..=MAX_STEPS).contains(&steps.len()) {
        return Err("A plan has 2 to 8 steps".into());
    }
    if card(&steps).chars().count() > MAX_CHARS {
        return Err("The plan is too long to show in full. Propose fewer steps.".into());
    }
    Ok(steps)
}

fn key<'a>(chord: impl Iterator<Item = &'a str>) -> String {
    let chord: Vec<_> = chord.map(|k| k.trim().to_ascii_lowercase()).collect();
    format!("key: {}", chord.join("+"))
}

/// The numbered list on the Confirm card.
pub(super) fn card(steps: &[String]) -> String {
    let numbered = steps.iter().enumerate();
    let lines: Vec<_> = numbered.map(|(i, s)| format!("{}. {s}", i + 1)).collect();
    lines.join("  ")
}

/// What `update` would be called in a plan, if a plan can hold it.
pub(super) fn name(update: &Update) -> Option<String> {
    Some(match update {
        Update::Ready(Action::Click {
            target: Target::Query(query),
            button: MouseButton::Left,
            count: 1,
        }) if !is_explicit_query(query) => format!("click: {}", query.trim()),
        Update::Ready(Action::Text(text)) => format!("type: {text}"),
        Update::Ready(Action::Key { chord }) => key(chord.iter().map(String::as_str)),
        Update::SemanticAction { intent, target, .. } => {
            let intent = intent.to_ascii_lowercase();
            if !matches!(intent.as_str(), "open_url" | "launch_app" | "focus_window") {
                return None;
            }
            format!("{intent}: {}", target.trim())
        }
        _ => return None,
    })
}

/// An approved plan and what is left of it.
pub(super) struct Approved {
    left: VecDeque<String>,
    until: Instant,
}

impl Approved {
    pub(super) fn new(steps: Vec<String>) -> Self {
        Self {
            left: steps.into(),
            until: Instant::now() + LIFETIME,
        }
    }

    /// Uses up the next step when `update` is exactly that step.
    pub(super) fn take(&mut self, update: &Update) -> bool {
        let planned = Instant::now() < self.until
            && name(update).is_some_and(|name| self.left.front() == Some(&name));
        if planned {
            self.left.pop_front();
        }
        planned
    }
}

/// Looking, waiting, hovering and scrolling do not end a plan.
pub(super) fn passive(update: &Update) -> bool {
    !super::gate::acts_on_desktop(update)
        || matches!(
            update,
            Update::Ready(Action::Move { .. } | Action::Scroll { .. })
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click(name: &str) -> Update {
        Update::Ready(Action::Click {
            target: Target::Query(name.into()),
            button: MouseButton::Left,
            count: 1,
        })
    }

    #[test]
    fn only_plain_steps_that_fit_the_card_make_a_plan() {
        let steps = parse("click: New\n\nKEY: Ctrl + L\ntype: a: b").unwrap();
        assert_eq!(steps, ["click: New", "key: ctrl+l", "type: a: b"]);
        assert_eq!(card(&steps), "1. click: New  2. key: ctrl+l  3. type: a: b");
        for bad in [
            "click: New",
            "click: New\nmove_file: a -> b",
            "click: New\ntype: ",
            "click: New\nclick",
            "click: New\ntype: abc\u{202e}def",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(parse(&format!("click: New\ntype: {}", "x".repeat(400))).is_err());
        assert!(parse(&"click: a\n".repeat(9)).is_err());
    }

    #[test]
    fn a_step_is_covered_once_in_order_and_word_for_word() {
        let mut plan = Approved::new(parse("click: New\ntype: hi").unwrap());
        assert!(!plan.take(&Update::Ready(Action::Text("hi".into()))));
        assert!(!plan.take(&click("New message")));
        assert!(plan.take(&click("New")));
        assert!(!plan.take(&click("New")));
        assert!(!plan.take(&Update::Ready(Action::Text("hi there".into()))));
        assert!(plan.take(&Update::Ready(Action::Text("hi".into()))));
        assert!(!plan.take(&Update::Ready(Action::Text("hi".into()))));
        let mut late = Approved::new(parse("click: New\ntype: hi").unwrap());
        late.until = Instant::now();
        assert!(!late.take(&click("New")));
    }
}
