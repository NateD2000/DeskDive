//! Fork (O2, part 3): runs an accepted recipe in the running DeskDive. Each step
//! is an ordinary request from outside, so Confirm, app trust, hand-back,
//! takeover and Stop apply as always. When something is not where it was, it
//! stops and asks instead of guessing.
use std::{collections::BTreeMap, time::Duration};

use tokio::time::{Instant, sleep};

use super::{
    Field, Place,
    recipe::{Act, Recipe, Step, Target as Goal, fill},
};
use crate::{
    control::{Action, Envelope, GrantOwner, SessionState, Update, blocked},
    desktop::{CaptureRequest, MouseButton, Rect},
    host::{Assessment, Host, HostObservation, Rejection, ReviewId, SubmissionOutcome},
    models::{Target, Verdict},
    trust_advice::clean_name,
};

/// Windows and dialogs may take this long to appear.
const PATIENCE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(250);
/// The card itself expires sooner; this only bounds a lost answer.
const REVIEW: Duration = Duration::from_secs(120);
// shortcut: a fixed pause instead of knowing when an app has settled; watch for
// focus changes if typing ever starts before a dialog is ready.
const SETTLE: Duration = Duration::from_millis(400);

/// A control on the screen, in pixels, and what it is called now.
#[derive(Clone, Debug, PartialEq)]
pub struct Spot {
    pub bounds: Rect,
    pub name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The person did the step.
    Done,
    Again,
    Stop,
}

/// The screen and the person, as this process sees them.
pub trait Local {
    fn front(&mut self) -> Place;
    /// The control itself, in the front window.
    fn control(&mut self, goal: &Goal) -> Option<Spot>;
    /// The same place in a window of about the same size.
    fn same_spot(&mut self, goal: &Goal) -> Option<Spot>;
    /// Whether typing would go into a password field.
    fn password(&mut self) -> bool;
    fn say(&mut self, text: &str);
    fn ask(&mut self, text: &str) -> Answer;
}

/// Which of the `found` controls is the recorded one. None when it is unclear.
pub(crate) fn choose(found: &[Field], goal: &Goal) -> Option<usize> {
    let only = |test: &dyn Fn(&Field) -> bool| {
        let mut hits = found
            .iter()
            .enumerate()
            .filter(|(_, field)| field.kind == goal.kind && test(field));
        let first = hits.next()?.0;
        hits.next().is_none().then_some(first)
    };
    let id = |field: &Field| goal.id.is_some() && field.id == goal.id;
    let name = |field: &Field| goal.name.is_some() && field.name == goal.name;
    only(&|field| id(field) && name(field))
        .or_else(|| only(&id))
        .or_else(|| only(&name))
}

/// One pixel at the recorded place, if the window is within a tenth of its size.
pub(crate) fn place_in(goal: &Goal, area: [i64; 4]) -> Option<Rect> {
    let ([px, py], [w, h]) = (goal.point?, goal.size?);
    let [x, y, now_w, now_h] = area;
    let close = |then: i64, now: i64| now > 0 && (now - then).abs() * 10 <= then;
    let inside = |part: f64| (0.0..1.0).contains(&part);
    if !close(w, now_w) || !close(h, now_h) || !inside(px) || !inside(py) {
        return None;
    }
    Some(Rect {
        x: (x + (px * now_w as f64) as i64).try_into().ok()?,
        y: (y + (py * now_h as f64) as i64).try_into().ok()?,
        width: 1,
        height: 1,
    })
}

/// The part of `r` that is on the captured screen.
fn clip(r: Rect, screen: Rect) -> Option<Rect> {
    let axis = |at: i32, size: u32, from: i32, room: u32| {
        let start = i64::from(at).max(from.into());
        let end = (i64::from(at) + i64::from(size)).min(i64::from(from) + i64::from(room));
        (end > start).then_some((start as i32, (end - start) as u32))
    };
    let (x, width) = axis(r.x, r.width, screen.x, screen.width)?;
    let (y, height) = axis(r.y, r.height, screen.y, screen.height)?;
    Some(Rect {
        x,
        y,
        width,
        height,
    })
}

fn same_app(a: Option<&str>, b: &str) -> bool {
    a.and_then(clean_name)
        .zip(clean_name(b))
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(&b))
}

fn semantic(intent: &str, target: &str, effect: &str) -> Update {
    Update::SemanticAction {
        intent: intent.into(),
        target: target.into(),
        expected_effect: effect.into(),
    }
}

struct Run<'a> {
    host: &'a dyn Host,
    local: &'a mut dyn Local,
    values: &'a BTreeMap<String, String>,
    /// The app the recorded steps are in, and the title it had.
    app: Option<(String, Option<String>)>,
}

/// Runs every step, then the check. `Err` says why it did not finish.
pub async fn run(
    host: &dyn Host,
    recipe: &Recipe,
    values: &BTreeMap<String, String>,
    local: &mut dyn Local,
) -> Result<String, String> {
    let mut run = Run {
        host,
        local,
        values,
        app: None,
    };
    let total = recipe.steps.len();
    let mut yours = 0;
    for (index, step) in recipe.steps.iter().enumerate() {
        let title = format!("{}/{total} {}", index + 1, step.label);
        run.local.say(&title);
        loop {
            let Err(reason) = run.step(step).await else {
                break;
            };
            match run.local.ask(&reason) {
                Answer::Done => {
                    yours += 1;
                    break;
                }
                Answer::Again => {}
                Answer::Stop => return Err(format!("Stopped at step {title}. {reason}")),
            }
        }
        sleep(SETTLE).await;
    }
    let helped = match yours {
        0 => String::new(),
        n => format!(" You did {n} of them."),
    };
    let Some(check) = &recipe.check else {
        return Ok(format!(
            "All {total} steps ran.{helped} There is no success check, so look at the result."
        ));
    };
    let check = fill(check, values)?;
    if check.trim_start().starts_with("text") {
        run.bring_back().await?;
    }
    run.submit(|_| Ok(semantic("check_result", &check, "The recipe worked")))
        .await
        .map_err(|e| format!("The steps ran, but the check failed ({check}): {e}"))?;
    Ok(format!(
        "All {total} steps ran and the check passed.{helped}"
    ))
}

impl Run<'_> {
    async fn step(&mut self, step: &Step) -> Result<(), String> {
        if let Act::Open { app, window } = &step.act {
            self.app = Some((app.clone(), window.clone()));
            return self.bring_back().await;
        }
        self.bring_back().await?;
        let action = match &step.act {
            Act::Open { .. } => unreachable!("handled above"),
            Act::Secret => {
                return Err("This part is yours, because it was not recorded.".into());
            }
            Act::Text(text) => {
                if self.local.password() {
                    return Err("The cursor is in a password field, so I typed nothing.".into());
                }
                Action::Text(fill(text, self.values)?)
            }
            Act::Key(keys) => Action::Key {
                chord: keys.clone(),
            },
            Act::Click {
                target,
                button,
                count,
            } => {
                let spot = self.find(target).await?;
                let button = match button.as_str() {
                    "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    _ => MouseButton::Left,
                };
                let count = *count;
                return self
                    .submit(move |view| {
                        Ok(Update::Ready(Action::Click {
                            target: aim(&spot, view)?,
                            button,
                            count,
                        }))
                    })
                    .await;
            }
            Act::Drag { from, to, button } => {
                if button != "left" {
                    return Err(format!("I can't drag with the {button} button."));
                }
                let from = self.find(from).await?;
                let to = self.find(to).await?;
                return self
                    .submit(move |view| {
                        Ok(Update::Ready(Action::Drag {
                            from: aim(&from, view)?,
                            to: aim(&to, view)?,
                        }))
                    })
                    .await;
            }
            Act::Scroll { target, notches } => {
                let spot = self.find(target).await?;
                let mut left = *notches;
                while left != 0 {
                    // The most one action may scroll.
                    let delta = left.clamp(-20, 20);
                    left -= delta;
                    self.submit(|view| {
                        Ok(Update::Ready(Action::Scroll {
                            target: aim(&spot, view)?,
                            delta,
                        }))
                    })
                    .await?;
                }
                return Ok(());
            }
        };
        self.submit(move |_| Ok(Update::Ready(action))).await
    }

    fn in_front(&mut self) -> bool {
        let front = self.local.front().app;
        self.app
            .as_ref()
            .is_none_or(|(app, _)| same_app(front.as_deref(), app))
    }

    async fn wait_front(&mut self) -> bool {
        let until = Instant::now() + PATIENCE;
        while !self.in_front() {
            if Instant::now() >= until {
                return false;
            }
            sleep(POLL).await;
        }
        true
    }

    /// Puts the app of the current steps in front, starting it if needed.
    async fn bring_back(&mut self) -> Result<(), String> {
        let Some((app, window)) = self.app.clone() else {
            return Ok(());
        };
        if self.in_front() {
            return Ok(());
        }
        let focus = |target: &str| {
            let update = semantic("focus_window", target, "The window is in front");
            move |_: &HostObservation| Ok(update.clone())
        };
        if let Err(error) = self.submit(focus(&app)).await {
            let missing = error.contains("no window matches");
            if missing {
                let name = clean_name(&app).ok_or("That is not a program name")?;
                self.submit(|_| Ok(semantic("launch_app", &name, "The app opens")))
                    .await?;
            } else if let Some(window) = window.filter(|_| error.contains("Ambiguous")) {
                // Several windows of that app: only the recorded title will do.
                self.submit(focus(&window)).await?;
            } else {
                return Err(error);
            }
        }
        if self.wait_front().await {
            Ok(())
        } else {
            Err(format!("{app} did not come to the front."))
        }
    }

    async fn find(&mut self, goal: &Goal) -> Result<Spot, String> {
        if goal.id.is_some() || goal.name.is_some() {
            let until = Instant::now() + PATIENCE;
            loop {
                if let Some(spot) = self.local.control(goal) {
                    return Ok(spot);
                }
                if Instant::now() >= until {
                    break;
                }
                sleep(POLL).await;
            }
        }
        self.local
            .same_spot(goal)
            .ok_or_else(|| format!("I can't find {}.", goal.query))
    }

    /// Sends one action and waits until it ran, a Confirm included.
    async fn submit(
        &mut self,
        update: impl FnOnce(&HostObservation) -> Result<Update, String>,
    ) -> Result<(), String> {
        const PAUSED: &str =
            "DeskDive is paused or waiting for you. Look at the bar, then try again.";
        let error = |e: crate::host::HostError| e.to_string();
        if blocked(self.host.status().await.map_err(error)?.state) {
            return Err(PAUSED.into());
        }
        let view = self
            .host
            .observe(CaptureRequest::default(), None)
            .await
            .map_err(error)?;
        let update = update(&view)?;
        let status = self.host.status().await.map_err(error)?;
        let header = Envelope {
            session_id: status.session_id,
            generation_id: status.generation_id,
            scene_revision: status.scene_revision,
            command_id: format!("recipe-{}", status.next_seq),
            seq: status.next_seq,
            observation_id: Some(view.observation_id),
        };
        let outcome = self
            .host
            .submit(Some(GrantOwner::Cli), header, update)
            .await
            .map_err(error)?;
        match outcome {
            SubmissionOutcome::Applied { verification, .. } => match verification {
                Assessment::Evidence(Verdict::Contradicted { reason }) => Err(reason),
                _ => Ok(()),
            },
            SubmissionOutcome::Reviewing(id) => self.confirmed(id).await,
            SubmissionOutcome::Planned(_) => {
                Err("DeskDive is in dry-run mode, so nothing happened.".into())
            }
            SubmissionOutcome::Block(_) => Err("Unexpected reply".into()),
            SubmissionOutcome::Rejected(rejection) => Err(match rejection {
                Rejection::Blocked(_) => PAUSED.into(),
                Rejection::Busy(owner) => format!("DeskDive is busy ({owner:?})."),
                Rejection::Nack { reason, .. }
                | Rejection::Failed(reason)
                | Rejection::Invalid(reason) => reason,
            }),
        }
    }

    async fn confirmed(&mut self, ReviewId(id): ReviewId) -> Result<(), String> {
        self.local.say("    Waiting for your Confirm on the bar");
        let until = Instant::now() + REVIEW;
        loop {
            let status = self.host.status().await.map_err(|e| e.to_string())?;
            if status.state != SessionState::Reviewing && blocked(status.state) {
                return Err(
                    "That was not confirmed, or it was interrupted. Resume DeskDive on the bar \
to try again."
                        .into(),
                );
            }
            let busy = matches!(
                status.state,
                SessionState::Running | SessionState::Reviewing
            );
            if status.review_id != Some(id) && !busy {
                return Ok(());
            }
            if Instant::now() >= until {
                return Err("No answer came from the Confirm.".into());
            }
            sleep(POLL).await;
        }
    }
}

/// A target by position that still carries its name, so the same words that
/// need a Confirm elsewhere need one here.
fn aim(spot: &Spot, view: &HostObservation) -> Result<Target, String> {
    let bounds = clip(spot.bounds, view.bounds).ok_or("That control is off the screen.")?;
    let query = match &spot.name {
        Some(name) => serde_json::json!({"bounds": bounds, "label": name}),
        None => serde_json::json!({"bounds": bounds}),
    };
    Ok(Target::Query(query.to_string()))
}

#[cfg(windows)]
mod windows_local {
    use std::io::{BufRead, IsTerminal, Write};

    use super::*;
    use crate::{desktop::win32::gdi::PhysicalPixels, teach::capture, uia::Reader};

    /// This computer, and the person at the prompt.
    pub(crate) struct Here;

    impl Local for Here {
        fn front(&mut self) -> Place {
            let _pixels = PhysicalPixels::enter();
            capture::front()
        }

        fn control(&mut self, goal: &Goal) -> Option<Spot> {
            let _pixels = PhysicalPixels::enter();
            let (mut spot, field) = Reader::new()?.find(goal)?;
            // A control that changed its name must not hide either one.
            if field.name != goal.name {
                spot.name = match (field.name, goal.name.clone()) {
                    (Some(now), Some(then)) => Some(format!("{now} (was {then})")),
                    (now, then) => now.or(then),
                };
            }
            Some(spot)
        }

        fn same_spot(&mut self, goal: &Goal) -> Option<Spot> {
            let _pixels = PhysicalPixels::enter();
            let bounds = place_in(goal, capture::front().area?)?;
            let now = Reader::new()
                .and_then(|reader| reader.at(bounds.x, bounds.y))
                .and_then(|field| field.name);
            // Something else is there now.
            if now.is_some() && goal.name.is_some() && now != goal.name {
                return None;
            }
            Some(Spot {
                bounds,
                name: now.or_else(|| goal.name.clone()),
            })
        }

        fn password(&mut self) -> bool {
            Reader::new()
                .and_then(|reader| reader.focused())
                .is_some_and(|field| field.password)
        }

        fn say(&mut self, text: &str) {
            println!("{text}");
        }

        fn ask(&mut self, text: &str) -> Answer {
            println!("    {text}");
            if !std::io::stdin().is_terminal() {
                return Answer::Stop;
            }
            loop {
                print!("    Do it yourself and press Enter, r to try again, or q to stop: ");
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                match std::io::stdin().lock().read_line(&mut line) {
                    Ok(0) | Err(_) => return Answer::Stop,
                    Ok(_) => {}
                }
                match line.trim().to_ascii_lowercase().as_str() {
                    "" => return Answer::Done,
                    "r" => return Answer::Again,
                    "q" => return Answer::Stop,
                    _ => {}
                }
            }
        }
    }
}

#[cfg(windows)]
pub(crate) use windows_local::Here;

#[cfg(test)]
mod tests {
    use super::*;

    fn field(id: &str, name: &str) -> Field {
        Field {
            id: Some(id.into()),
            name: Some(name.into()),
            kind: Some("button".into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_control_is_chosen_only_when_it_is_clear() {
        let goal = |id: &str, name: &str| Goal {
            id: Some(id.into()),
            name: Some(name.into()),
            kind: Some("button".into()),
            ..Default::default()
        };
        let found = [
            field("1", "Save"),
            field("1", "Cancel"),
            field("2", "Help"),
            field("3", "More"),
            field("4", "More"),
        ];
        assert_eq!(choose(&found, &goal("1", "Cancel")), Some(1));
        assert_eq!(choose(&found, &goal("2", "Renamed")), Some(2));
        assert_eq!(choose(&found, &goal("9", "Save")), Some(0));
        assert_eq!(choose(&found, &goal("9", "More")), None);
        assert_eq!(choose(&found, &goal("1", "Gone")), None);
        assert_eq!(choose(&found, &Goal::default()), None);
        let link = Goal {
            kind: Some("link".into()),
            ..goal("2", "Help")
        };
        assert_eq!(choose(&found, &link), None);
    }

    #[test]
    fn the_same_spot_needs_a_window_of_about_the_same_size() {
        let goal = Goal {
            point: Some([0.5, 0.1]),
            size: Some([1000, 500]),
            ..Default::default()
        };
        let at = |area| place_in(&goal, area).map(|r| (r.x, r.y));
        assert_eq!(at([200, 50, 1000, 500]), Some((700, 100)));
        assert_eq!(at([-1000, 0, 1100, 450]), Some((-450, 45)));
        assert_eq!(at([0, 0, 1101, 500]), None);
        assert_eq!(at([0, 0, 1000, 300]), None);
        assert_eq!(place_in(&Goal::default(), [0, 0, 1000, 500]), None);
    }
}
