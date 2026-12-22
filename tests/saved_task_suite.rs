//! Fork (B9): "run <name>" typed in the bar becomes the saved request.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use deskdive::{control::*, models::BrainInput, overlay::OverlayEvent};
use support::*;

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
