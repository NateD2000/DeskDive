//! Fork (B9): "run <name>" typed in the bar becomes the saved request.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use deskdive::desktop::InputKind;
use deskdive::{
    control::*,
    models::{BrainEvent, BrainInput},
    overlay::OverlayEvent,
};
use support::*;

// The switch is shared by the whole program, so these tests take turns.
static SWITCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn key(key: &str) -> InputKind {
    InputKind::Key {
        key: key.into(),
        pressed: true,
    }
}

fn texts(io: &Harness) -> Vec<String> {
    let inputs = io.brain_inputs.lock().unwrap();
    let texts = inputs.iter().filter_map(|input| match input {
        BrainInput::Text(text) => Some(text.clone()),
        _ => None,
    });
    texts.collect()
}

#[tokio::test]
async fn the_bar_runs_a_saved_task_only_while_the_switch_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tasks.json");
    saved::save(&file, "backup", "Copy my photos to drive D", None).unwrap();
    let _on = SWITCH.lock().await;
    for (on, sent) in [(true, "Copy my photos to drive D"), (false, "Run backup.")] {
        saved::enable(on.then(|| file.clone()));
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        control.begin_edit().await.unwrap();
        io.hud
            .push(OverlayEvent::SubmitCommand("Run backup.".into()));
        for _ in 0..80 {
            if !texts(&io).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(texts(&io), [sent]);
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..80 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn a_queue_goes_on_after_success_and_stops_when_paused() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tasks.json");
    saved::save(&file, "backup", "Copy my photos", None).unwrap();
    let _on = SWITCH.lock().await;
    let reports = dir.path().join("reports.jsonl");
    report::enable(Some(reports.clone()));
    saved::enable(Some(file));
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.begin_edit().await.unwrap();
    let text = "queue: open mail; run backup; close mail";
    io.hud.push(OverlayEvent::SubmitCommand(text.into()));
    until("the first", || texts(&io).len() == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(texts(&io), ["open mail"], "one at a time");
    let brain = io.brains.lock().unwrap().last().unwrap().1.clone();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    until("the second", || texts(&io).len() == 2).await;
    assert_eq!(texts(&io)[1], "Copy my photos");
    io.physical(key("a"));
    for _ in 0..80 {
        if control.status().await.unwrap().state == SessionState::Paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    control.resume().await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(texts(&io).len(), 2, "the third must not start by itself");
    let ended: Vec<_> = report::read(&reports)
        .into_iter()
        .map(|r| (r.request, r.outcome))
        .collect();
    assert_eq!(
        ended,
        [
            ("open mail".into(), CommandOutcome::Completed),
            ("Copy my photos".into(), CommandOutcome::Cancelled),
        ]
    );
    report::enable(None);
    saved::enable(None);
}
