//! Fork (O13): Claude Code handoffs through the real control loop.
#[path = "control_support.rs"]
pub mod support;

use std::sync::Arc;

use deskdive::control::*;
use support::*;

async fn hand_off(mode: ExecutionMode, target: &str) -> (Arc<Harness>, ResultMsg) {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: mode,
            ..config()
        })
        .await;
    let update = Update::SemanticAction {
        intent: "write_handoff".into(),
        target: target.into(),
        expected_effect: "Written".into(),
    };
    let status = control.status().await.unwrap();
    let result = control.submit(envelope(&status), update).await.unwrap();
    assert_eq!(control.status().await.unwrap().review_id, None);
    (io, result)
}

// One test, because the switch is shared by the whole program.
#[tokio::test]
async fn a_handoff_is_only_written_down() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("handoff.md");
    handoff::enable(Some(file.clone()));

    let (_, result) = hand_off(ExecutionMode::DryRun, "Sort the photos").await;
    assert!(!matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert!(!file.exists(), "a dry run writes nothing");

    let task = "Delete the empty folders in C:\\a.\nKeep the rest.";
    let (io, result) = hand_off(ExecutionMode::StepConfirm, task).await;
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert_eq!(handoff::load(&file).unwrap(), task);
    assert!(io.applied.lock().unwrap().is_empty());

    let (_, result) = hand_off(ExecutionMode::Standard, "hidden\u{202e}text").await;
    assert!(matches!(result, ResultMsg::Failed(_)), "{result:?}");
    assert_eq!(
        handoff::load(&file).unwrap(),
        task,
        "a bad one replaces nothing"
    );
    handoff::enable(None);
}
