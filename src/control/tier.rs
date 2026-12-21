//! Fork (phone approval, step 1): which reviews a phone may ever approve. Only
//! this code decides, from the action and the app in front. No model, tool or
//! relay can set it, and whatever is not clearly fine needs the desk.
use std::collections::BTreeMap;

use super::{Action, ExecutionMode, Target, Update, gate, owner::admission as app};
use crate::desktop::WindowInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// The physical Confirm at this computer.
    Local,
    /// That, or a passkey approval from the phone.
    Remote,
}

/// Enter runs a command in these, and Explorer also owns the Run box.
const COMMAND_APPS: &[&str] = &[
    "alacritty",
    "cmd",
    "code",
    "conhost",
    "cursor",
    "devenv",
    "explorer",
    "mintty",
    "openconsole",
    "powershell",
    "powershell_ise",
    "pwsh",
    "warp",
    "wezterm-gui",
    "windowsterminal",
    "wsl",
];

/// Words that keep a button at the desk, on top of the ones that always need a
/// Confirm.
const DESK_WORDS: &[&str] = &[
    "accept",
    "agree",
    "authorise",
    "authorize",
    "clear",
    "confirm",
    "discard",
    "donate",
    "empty",
    "funds",
    "install",
    "money",
    "order",
    "payment",
    "reset",
    "run",
    "share",
    "sign",
    "subscribe",
    "transfer",
    "uninstall",
    "wipe",
    "wire",
];

/// Whether a phone may approve `update` in the window in front.
pub fn tier(
    update: &Update,
    window: Option<&WindowInfo>,
    process: Option<&str>,
    app_trust: &BTreeMap<String, ExecutionMode>,
    local_only_apps: &[String],
) -> Tier {
    let Some(window) = window else {
        return Tier::Local;
    };
    let process = process.unwrap_or_default().to_lowercase();
    let program = process.strip_suffix(".exe").unwrap_or(&process);
    let title = window.title.to_lowercase();
    // The owner must have classified the app itself. A title is not enough,
    // because a web page sets it.
    let classified = app_trust
        .keys()
        .any(|key| app::names_app(key, window, &process));
    let desk_app = COMMAND_APPS.contains(&program)
        || local_only_apps.iter().any(|key| {
            app::names_app(key, window, &process) || title.contains(&key.to_lowercase())
        });
    if classified && !desk_app && !app::sensitive_title(window) && plain(update) {
        Tier::Remote
    } else {
        Tier::Local
    }
}

/// The actions a phone may approve. Everything unlisted is for the desk.
fn plain(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Click {
            target: Target::Query(query),
            ..
        }) => plain_label(query),
        Update::Ready(Action::Key { chord }) => {
            let chord = chord.join("+").to_ascii_lowercase();
            matches!(
                chord.as_str(),
                "enter" | "return" | "ctrl+enter" | "ctrl+w" | "alt+f4" | "tab" | "escape"
            )
        }
        Update::Ready(Action::Text(text)) => {
            !gate::requires_review(update) && !crate::config::looks_secret(text)
        }
        Update::Ready(Action::Scroll { .. } | Action::Move { .. }) => true,
        // A bare point has no name to show or judge. Plans, blocks, files,
        // pasting, links and drags do more than a phone can show.
        _ => false,
    }
}

/// Send, Submit and Publish are fine from the phone, unless the label also
/// says something that is not.
fn plain_label(query: &str) -> bool {
    let label = crate::models::motor::label(query);
    let rest: Vec<String> = label
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty() && !matches!(*word, "send" | "submit" | "publish"))
        .map(str::to_owned)
        .collect();
    !label.trim().is_empty()
        && !gate::destructive(&rest.join(" "))
        && !rest.iter().any(|word| DESK_WORDS.contains(&word.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::MouseButton;

    fn click(label: &str) -> Update {
        Update::Ready(Action::Click {
            target: Target::Query(label.into()),
            button: MouseButton::Left,
            count: 1,
        })
    }

    fn key(chord: &[&str]) -> Update {
        Update::Ready(Action::Key {
            chord: chord.iter().map(|key| (*key).into()).collect(),
        })
    }

    fn text(text: &str) -> Update {
        Update::Ready(Action::Text(text.into()))
    }

    fn semantic(intent: &str) -> Update {
        Update::SemanticAction {
            intent: intent.into(),
            target: "x".into(),
            expected_effect: "y".into(),
        }
    }

    fn at(update: &Update, process: &str, title: &str) -> Tier {
        let window = WindowInfo {
            id: "1".into(),
            title: title.into(),
            app: Some("Class".into()),
            editable: None,
            bounds: None,
        };
        let trust = ["slack", "WindowsTerminal", "Code", "Banker", "Acme"]
            .map(|app| (app.to_owned(), ExecutionMode::Standard))
            .into();
        let desk = ["Banker".to_owned(), "Fidelity".to_owned()];
        tier(update, Some(&window), Some(process), &trust, &desk)
    }

    #[test]
    fn only_plain_actions_can_be_approved_by_phone() {
        for update in [
            click("Send button"),
            click("Submit"),
            click("Publish post"),
            click("Next"),
            click(r#"{"bounds":{"x":1,"y":2,"width":3,"height":4},"label":"Send"}"#),
            key(&["Enter"]),
            key(&["Ctrl", "W"]),
            key(&["Alt", "F4"]),
            text("See you at noon"),
        ] {
            assert_eq!(at(&update, "slack.exe", "Chat"), Tier::Remote, "{update:?}");
        }
        for update in [
            click("Delete"),
            click("Send payment, pay now"),
            click("Submit and transfer"),
            click("Send and delete"),
            click("Place order"),
            click("Allow"),
            click("Grant permission"),
            click("Open terminal"),
            click("支付"),
            click("发送"),
            click(""),
            click(r#"{"bounds":{"x":1,"y":2,"width":3,"height":4},"label":"Delete"}"#),
            click(r#"{"bounds":{"x":1,"y":2,"width":3,"height":4}}"#),
            key(&["Delete"]),
            key(&["Backspace"]),
            key(&["Ctrl", "Shift", "Delete"]),
            key(&["Win", "R"]),
            text("rm -rf /"),
            text("line\n"),
            semantic("move_file"),
            semantic("open_url"),
            semantic("clipboard_paste"),
            Update::Ready(Action::Click {
                target: Target::Point(crate::desktop::NormPoint { x: 0.5, y: 0.5 }),
                button: MouseButton::Left,
                count: 1,
            }),
        ] {
            assert_eq!(at(&update, "slack.exe", "Chat"), Tier::Local, "{update:?}");
        }
    }

    #[test]
    fn the_app_must_be_one_the_owner_classified() {
        let send = click("Send");
        assert_eq!(at(&send, "Slack.exe", "Chat"), Tier::Remote);
        assert_eq!(at(&send, "other.exe", "Chat"), Tier::Local);
        // A page can put any name in its title, which only ever tightens.
        assert_eq!(at(&send, "chrome.exe", "slack"), Tier::Local);
        assert_eq!(at(&send, "slack.exe", "Fidelity"), Tier::Local);
        assert_eq!(at(&send, "banker.exe", "Home"), Tier::Local);
        assert_eq!(at(&send, "slack.exe", "Checkout"), Tier::Local);
        // Enter runs whatever is typed there, even with a rule for the app.
        let enter = key(&["Enter"]);
        assert_eq!(at(&enter, "WindowsTerminal.exe", "x"), Tier::Local);
        assert_eq!(at(&enter, "Code.exe", "x"), Tier::Local);
        assert_eq!(tier(&send, None, None, &BTreeMap::new(), &[]), Tier::Local);
    }
}
