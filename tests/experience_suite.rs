//! Fork (B4): a request that finished well comes back as a hint next time.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use deskdive::{
    control::*,
    desktop::Primitive,
    models::{BrainEvent, BrainInput},
};
use support::*;

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..80 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

fn texts(io: &Harness) -> Vec<String> {
    let inputs = io.brain_inputs.lock().unwrap();
    let texts = inputs.iter().filter_map(|input| match input {
        BrainInput::Text(text) => Some(text.clone()),
        _ => None,
    });
    texts.collect()
}

fn keys(io: &Harness) -> usize {
    let applied = io.applied.lock().unwrap();
    applied
        .iter()
        .filter(|(_, p)| matches!(p, Primitive::Key { .. }))
        .count()
}

#[tokio::test]
async fn finished_steps_are_offered_for_the_same_request_later() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("experience.jsonl");
    experience::enable(Some(file.clone()));
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("make a new tab".into()).await.unwrap();
    until("the request", || texts(&io).len() == 1).await;
    assert_eq!(texts(&io)[0], "make a new tab");
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    for (n, chord) in [["Ctrl", "T"], ["Ctrl", "L"]].into_iter().enumerate() {
        let status = control.status().await.unwrap();
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: envelope(&status),
                update: Update::Ready(Action::Key {
                    chord: chord.map(String::from).to_vec(),
                }),
            })
            .unwrap();
        until("the key press", || keys(&io) == n + 1).await;
    }
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    until("the saved steps", || {
        std::fs::read_to_string(&file).is_ok_and(|t| t.contains("key: ctrl+l"))
    })
    .await;
    until("the end of the request", || {
        io.brain_inputs.lock().unwrap().len() >= 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    control.command("please make new tab".into()).await.unwrap();
    until("the second request", || texts(&io).len() == 2).await;
    let second = &texts(&io)[1];
    assert!(second.starts_with("please make new tab\n\n(DeskDive note"));
    assert!(second.contains("1. key: ctrl+t  2. key: ctrl+l"));
    experience::enable(None);
}
