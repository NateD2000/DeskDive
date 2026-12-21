//! Fork (O1): one Confirm for a plan, through the real control loop.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use deskdive::{
    control::*,
    desktop::MouseButton,
    models::{BrainEvent, BrainInput, Target},
    overlay::PillState,
};
use support::*;

const PLAN: &str = "propose_plan";

fn semantic(intent: &str, target: &str) -> Update {
    Update::SemanticAction {
        intent: intent.into(),
        target: target.into(),
        expected_effect: "Done".into(),
    }
}

fn click(name: &str) -> Update {
    Update::Ready(Action::Click {
        target: Target::Query(name.into()),
        button: MouseButton::Left,
        count: 1,
    })
}

fn text(text: &str) -> Update {
    Update::Ready(Action::Text(text.into()))
}

fn results(io: &Harness) -> Vec<ResultMsg> {
    let inputs = io.brain_inputs.lock().unwrap();
    inputs
        .iter()
        .filter_map(|input| match input {
            BrainInput::ToolResult { result, .. } => Some(result.clone()),
            _ => None,
        })
        .collect()
}

async fn wait(what: &str, done: impl AsyncFn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// A session confirming every step, with a command running.
async fn start() -> (Arc<Harness>, ControlHandle) {
    start_with(None).await
}

async fn start_with(rule: Option<ExecutionMode>) -> (Arc<Harness>, ControlHandle) {
    let app_trust = rule.map(|mode| ("Editor".to_string(), mode));
    plan::enable(true);
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::StepConfirm,
            app_trust: Arc::new(app_trust.into_iter().collect()),
            ..config()
        })
        .await;
    control.command("go".into()).await.unwrap();
    wait("brain", async || !io.brains.lock().unwrap().is_empty()).await;
    (io, control)
}

/// The model's tool call. Returns the review it caused, if any.
async fn call(io: &Harness, control: &ControlHandle, update: Update) -> Option<u64> {
    let before = results(io).len();
    let envelope = envelope(&control.status().await.unwrap());
    let brain = io.brains.lock().unwrap()[0].1.clone();
    brain
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    wait("tool call", async || {
        results(io).len() > before || control.status().await.unwrap().review_id.is_some()
    })
    .await;
    control.status().await.unwrap().review_id
}

async fn approve(io: &Harness, control: &ControlHandle, plan: &str) {
    let id = call(io, control, semantic(PLAN, plan))
        .await
        .expect("a card");
    // Its deadline and pin arrive with the presented card.
    wait("card", async || {
        matches!(
            io.scenes.lock().unwrap().last().map(|s| s.pill.clone()),
            Some(PillState::Reviewing(_))
        )
    })
    .await;
    let before = results(io).len();
    wait("approval", async || {
        io.confirm(id);
        results(io).len() > before
    })
    .await;
    let last = results(io).pop().unwrap();
    assert!(matches!(last, ResultMsg::Verified(_)), "{last:?}");
}

#[tokio::test]
async fn one_confirm_covers_the_shown_steps_once() {
    let (io, control) = start().await;
    approve(&io, &control, "type: one\ntype: two").await;
    let shown = format!("{:?}", io.scenes.lock().unwrap());
    assert!(shown.contains("1. type: one  2. type: two"), "{shown}");
    assert!(io.applied.lock().unwrap().is_empty());
    for step in ["one", "two"] {
        assert_eq!(call(&io, &control, text(step)).await, None, "{step}");
    }
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    // Used up.
    assert!(call(&io, &control, text("three")).await.is_some());
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_different_step_asks() {
    let (io, control) = start().await;
    approve(&io, &control, "type: one\ntype: two").await;
    assert!(call(&io, &control, text("other")).await.is_some());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_send_in_an_approved_plan_still_asks() {
    let (io, control) = start().await;
    approve(&io, &control, "click: Send\ntype: one").await;
    assert!(call(&io, &control, click("Send")).await.is_some());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_plan_that_cannot_be_shown_is_refused_without_a_card() {
    let (io, control) = start().await;
    let bad = semantic(PLAN, "click: New\nformat: C");
    assert_eq!(call(&io, &control, bad).await, None);
    let last = results(&io).pop().unwrap();
    assert!(matches!(last, ResultMsg::Failed(_)), "{last:?}");
}

#[tokio::test]
async fn an_outside_client_cannot_propose_or_use_a_plan() {
    let (io, control) = start().await;
    let outside = async |update| {
        let status = control.status().await.unwrap();
        control.submit(envelope(&status), update).await
    };
    let asked = outside(semantic(PLAN, "type: one\ntype: two")).await;
    assert!(matches!(asked, Ok(ResultMsg::Failed(_))), "{asked:?}");
    approve(&io, &control, "type: one\ntype: two").await;
    let used = outside(text("one")).await;
    assert!(
        matches!(used, Ok(ResultMsg::Nack { .. }) | Err(_)),
        "{used:?}"
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_app_rule_beats_the_plan_and_the_session_mode() {
    // This app confirms every step, plan or not.
    let (io, control) = start_with(Some(ExecutionMode::StepConfirm)).await;
    approve(&io, &control, "type: one\ntype: two").await;
    assert!(call(&io, &control, text("one")).await.is_some());
    assert!(io.applied.lock().unwrap().is_empty());
    // This app types without asking, and the typing really happens.
    let (io, control) = start_with(Some(ExecutionMode::Standard)).await;
    assert_eq!(call(&io, &control, text("one")).await, None);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}
