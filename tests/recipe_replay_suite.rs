//! Fork (O2, part 3): recipes replayed through the real control loop.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use deskdive::{
    control::{ControlHandle, SessionState, success},
    desktop::{Primitive, Rect},
    host::LocalHost,
    teach::{
        Place,
        recipe::{Act, Recipe, Step, Target},
        replay::{Answer, Local, Spot, run},
    },
};
use support::*;

/// A screen with one control, and a person with fixed answers.
#[derive(Default)]
struct Desk {
    app: &'static str,
    control: Option<&'static str>,
    password: bool,
    answers: Vec<Answer>,
    asked: Vec<String>,
}

impl Local for Desk {
    fn front(&mut self) -> Place {
        Place {
            app: Some(self.app.into()),
            ..Default::default()
        }
    }

    fn control(&mut self, _: &Target) -> Option<Spot> {
        self.control.map(|name| Spot {
            bounds: Rect {
                x: 100,
                y: 100,
                width: 21,
                height: 21,
            },
            name: Some(name.into()),
        })
    }

    fn same_spot(&mut self, _: &Target) -> Option<Spot> {
        None
    }

    fn password(&mut self) -> bool {
        self.password
    }

    fn say(&mut self, _: &str) {}

    fn ask(&mut self, text: &str) -> Answer {
        self.asked.push(text.into());
        if self.answers.is_empty() {
            Answer::Stop
        } else {
            self.answers.remove(0)
        }
    }
}

fn desk(control: Option<&'static str>, answers: &[Answer]) -> Desk {
    Desk {
        app: "Editor.exe",
        control,
        answers: answers.into(),
        ..Default::default()
    }
}

fn recipe(acts: Vec<Act>) -> Recipe {
    let open = Act::Open {
        app: "editor.exe".into(),
        window: None,
    };
    let steps = std::iter::once(open)
        .chain(acts)
        .map(|act| Step {
            label: "Step".into(),
            act,
            frame: None,
        })
        .collect();
    let mut recipe = Recipe::new("Test".into(), steps);
    recipe.check = Some("window: {title}".into());
    recipe
}

fn click() -> Act {
    Act::Click {
        target: Target {
            name: Some("Save".into()),
            kind: Some("button".into()),
            query: "Save button".into(),
            ..Default::default()
        },
        button: "left".into(),
        count: 1,
    }
}

async fn start() -> (Arc<Harness>, ControlHandle) {
    success::enable(true);
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    (io, control)
}

async fn play(control: &ControlHandle, acts: Vec<Act>, desk: &mut Desk) -> Result<String, String> {
    let values = [("title".to_owned(), "Draft".to_owned())].into();
    let host = LocalHost::new(control.clone());
    run(&host, &recipe(acts), &values, desk).await
}

fn typed(io: &Harness) -> Vec<String> {
    let applied = io.applied.lock().unwrap();
    applied
        .iter()
        .filter_map(|(_, primitive)| match primitive {
            Primitive::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn clicks(io: &Harness) -> usize {
    let applied = io.applied.lock().unwrap();
    applied
        .iter()
        .filter(|(_, primitive)| matches!(primitive, Primitive::Click { .. }))
        .count()
}

async fn wait_for_review(control: &ControlHandle) -> u64 {
    for _ in 0..200 {
        let status = control.status().await.unwrap();
        if status.state == SessionState::Reviewing
            && let Some(id) = status.review_id
        {
            // The card ignores a click that comes right after it appears.
            tokio::time::sleep(Duration::from_millis(400)).await;
            return id;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no review");
}

#[tokio::test]
async fn steps_run_in_order_with_blanks_filled_and_end_with_the_check() {
    let (io, control) = start().await;
    let mut desk = desk(Some("Save"), &[]);
    let acts = vec![Act::Text("{title} {{1}}".into()), click()];
    let done = play(&control, acts, &mut desk).await.unwrap();
    assert!(done.contains("check passed"), "{done}");
    assert_eq!(typed(&io), ["Draft {1}"]);
    assert_eq!((clicks(&io), desk.asked.len()), (1, 0));
}

#[tokio::test]
async fn a_control_now_called_delete_still_needs_a_confirm() {
    let (io, control) = start().await;
    let mut yes = desk(Some("Delete"), &[]);
    let answer = async {
        let id = wait_for_review(&control).await;
        assert_eq!(clicks(&io), 0);
        io.confirm(id);
    };
    let (done, ()) = tokio::join!(play(&control, vec![click()], &mut yes), answer);
    assert!(done.is_ok(), "{done:?}");
    assert_eq!(clicks(&io), 1);

    let mut no = desk(Some("Delete"), &[]);
    let answer = async {
        let id = wait_for_review(&control).await;
        control.cancel_review(id).await.unwrap();
    };
    let (done, ()) = tokio::join!(play(&control, vec![click()], &mut no), answer);
    assert!(done.is_err());
    assert_eq!((clicks(&io), no.asked.len()), (1, 1));
}

#[tokio::test]
async fn it_asks_instead_of_guessing() {
    let (io, control) = start().await;
    let mut lost = desk(None, &[]);
    let error = play(&control, vec![click()], &mut lost).await.unwrap_err();
    assert!(error.contains("can't find Save"), "{error}");

    let mut secret = desk(None, &[Answer::Done]);
    let done = play(&control, vec![Act::Secret], &mut secret).await;
    assert!(done.unwrap().contains("You did 1"));

    let mut field = desk(None, &[]);
    field.password = true;
    let text = || vec![Act::Text("abc".into())];
    assert!(play(&control, text(), &mut field).await.is_err());

    // Someone paused it: nothing goes through until they resume it.
    control.pause().await.unwrap();
    let mut paused = desk(None, &[Answer::Again]);
    assert!(play(&control, text(), &mut paused).await.is_err());
    assert_eq!(paused.asked.len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_check_is_a_failed_run() {
    let (_io, control) = start().await;
    let host = LocalHost::new(control);
    let values = [("title".to_owned(), "Expense saved".to_owned())].into();
    let mut desk = desk(None, &[]);
    let error = run(&host, &recipe(Vec::new()), &values, &mut desk)
        .await
        .unwrap_err();
    assert!(error.contains("check failed"), "{error}");
}
