//! Fork (O11): success checks through the real control loop.
#[path = "control_support.rs"]
pub mod support;

use std::{fs, sync::Arc};

use deskdive::control::*;
use support::*;

// One test, because it points the whole process at a temporary home folder.
#[tokio::test]
async fn a_check_reports_the_truth_without_asking_or_touching_anything() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let home = std::path::PathBuf::from(home.to_string_lossy().replace(r"\\?\", ""));
    unsafe {
        std::env::set_var("USERPROFILE", &home);
        std::env::set_var("HOME", &home);
    }
    success::enable(true);
    fs::write(home.join("a.txt"), "a").unwrap();
    let io = Arc::new(Harness::default());
    // The strictest mode still lets it look.
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::StepConfirm,
            ..config()
        })
        .await;
    let check = async |target: String| {
        let update = Update::SemanticAction {
            intent: "check_result".into(),
            target,
            expected_effect: "Done".into(),
        };
        let status = control.status().await.unwrap();
        let result = control.submit(envelope(&status), update).await.unwrap();
        assert_eq!(control.status().await.unwrap().review_id, None);
        result
    };
    for good in [
        format!("file: {}", home.join("a.txt").display()),
        "window: draft".into(),
    ] {
        let result = check(good).await;
        assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    }
    for bad in [
        format!("file: {}", home.join("b.txt").display()),
        r"file: C:\Windows\win.ini".into(),
        "window: Expense saved".into(),
        "looks good".into(),
    ] {
        let result = check(bad).await;
        assert!(matches!(result, ResultMsg::Failed(_)), "{result:?}");
    }
    assert!(io.applied.lock().unwrap().is_empty());
}
