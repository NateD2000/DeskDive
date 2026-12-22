//! Fork (B2): direct file actions through the real control loop.
#[path = "control_support.rs"]
pub mod support;

use std::{fs, sync::Arc, time::Duration};

use deskdive::{
    control::*,
    models::{BrainInput, Verdict},
    overlay::{OverlayEvent, PillState, ReviewAction},
};
use support::*;

async fn submit(
    control: &ControlHandle,
    intent: &str,
    target: String,
) -> Result<ResultMsg, ControlError> {
    let update = Update::SemanticAction {
        intent: intent.into(),
        target,
        expected_effect: "Done".into(),
    };
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
}

// One test, because it points the whole process at a temporary home folder.
#[tokio::test]
async fn a_move_waits_for_confirm_and_a_bad_path_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let plain = home.to_string_lossy().replace(r"\\?\", "");
    let home = std::path::PathBuf::from(plain);
    unsafe {
        std::env::set_var("USERPROFILE", &home);
        std::env::set_var("HOME", &home);
    }
    files::enable(true);
    undo::enable(true);
    let (from, to) = (home.join("a.txt"), home.join("b.txt"));
    fs::write(&from, "a").unwrap();
    let io = Arc::new(Harness::default());
    let control = io.start().await;

    // A folder is harmless, so it is made without asking.
    let made = submit(
        &control,
        "make_folder",
        home.join("New").display().to_string(),
    )
    .await;
    assert!(
        matches!(
            &made,
            Ok(ResultMsg::Verified(Evidence {
                verdict: Verdict::Confirmed { .. },
                ..
            }))
        ),
        "{made:?}"
    );
    assert!(home.join("New").is_dir());

    let result = submit(
        &control,
        "move_file",
        format!("{} -> {}", from.display(), to.display()),
    )
    .await
    .unwrap();
    assert!(matches!(result, ResultMsg::Nack { .. }), "{result:?}");
    assert!(from.exists() && !to.exists());
    let id = control.status().await.unwrap().review_id.unwrap();
    match &io.scenes.lock().unwrap().last().unwrap().pill {
        PillState::Reviewing(prompt) => {
            let shown = format!("{prompt:?}");
            assert!(shown.contains(&format!("{:?}", ReviewAction::File("Move file"))));
            assert!(shown.contains("a.txt -> b.txt"), "{shown}");
        }
        other => panic!("{other:?}"),
    }
    io.confirm(id);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !to.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!from.exists());
    // The mouse and keyboard were never touched.
    assert!(io.applied.lock().unwrap().is_empty());

    tokio::time::timeout(Duration::from_secs(5), async {
        while control.status().await.unwrap().state != SessionState::Ready {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Checked before anyone is asked: the destination already exists.
    let taken = format!("{} -> {}", to.display(), home.join("New").display());
    let refused = submit(&control, "move_file", taken).await;
    assert!(matches!(refused, Ok(ResultMsg::Failed(_))), "{refused:?}");
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    let refused = submit(&control, "make_folder", r"C:\Windows\Temp\deskdive".into()).await;
    assert!(
        matches!(refused, Ok(ResultMsg::Failed(_))),
        "a refusal must go back to the model: {refused:?}"
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);

    // O3: the refused steps above are not in the list, only what was done.
    let status = control.status().await.unwrap();
    let typed = Update::Ready(Action::Text("hello".into()));
    control.submit(envelope(&status), typed).await.unwrap();
    control.begin_edit().await.unwrap();
    io.hud
        .push(OverlayEvent::SubmitCommand("undo last 3".into()));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !from.exists() || home.join("New").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        while !io
            .brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|input| matches!(input, BrainInput::Text(text) if text.contains("1. type: hello")))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!to.exists());
}
