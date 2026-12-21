//! Fork (O2, part 1): records one demonstration of a task: what was clicked and
//! what was typed. Only the owner starts it, a badge shows the whole time, and
//! it stays on this computer. Later parts turn a trace into a recipe.
use std::{
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
    cli::TeachCommand,
    config::{AppConfig, looks_secret},
    telemetry::timeline,
};

#[cfg(windows)]
mod capture;

const TRACE: &str = "trace.jsonl";

/// A control, as Windows describes it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Field {
    pub name: Option<String>,
    pub kind: Option<String>,
    pub id: Option<String>,
    pub class: Option<String>,
    #[serde(skip)]
    pub password: bool,
}

/// The window an event went to. `area` is x, y, width and height in pixels.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Place {
    pub app: Option<String>,
    pub window: Option<String>,
    pub area: Option<[i64; 4]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Start {
        version: u32,
        name: String,
    },
    Down {
        ms: u64,
        button: String,
        at: [i32; 2],
        place: Place,
        field: Option<Field>,
        frame: String,
    },
    Up {
        ms: u64,
        button: String,
        at: [i32; 2],
    },
    Scroll {
        ms: u64,
        delta: i32,
        at: [i32; 2],
    },
    Key {
        ms: u64,
        keys: Vec<String>,
        place: Place,
    },
    /// `text` is missing when it was, or may have been, a secret.
    Text {
        ms: u64,
        text: Option<String>,
        place: Place,
        field: Option<Field>,
    },
}

/// Terminals ask for passwords without telling Windows, so nothing typed in one
/// is kept.
const TERMINALS: [&str; 9] = [
    "windowsterminal",
    "openconsole",
    "conhost",
    "cmd",
    "powershell",
    "pwsh",
    "mintty",
    "alacritty",
    "wezterm-gui",
];

const SECRET_WORDS: [&str; 11] = [
    "pin", "code", "card", "cvv", "cvc", "otp", "ssn", "secret", "token", "iban", "routing",
];

fn names_a_secret(text: &str) -> bool {
    let mut spaced = String::new();
    let mut lower = false;
    for c in text.chars() {
        if lower && c.is_uppercase() {
            spaced.push(' ');
        }
        lower = c.is_lowercase();
        spaced.extend(c.to_lowercase());
    }
    spaced
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.starts_with("pass") || SECRET_WORDS.contains(&word))
}

/// Text is kept only when it surely went into a plain text field.
fn may_keep(place: &Place, field: Option<&Field>) -> bool {
    let Some(field) = field else {
        return false;
    };
    let terminal = place.app.as_deref().is_none_or(|app| {
        let app = app.to_ascii_lowercase();
        TERMINALS.contains(&app.trim_end_matches(".exe"))
    });
    let plain = matches!(
        field.kind.as_deref(),
        Some("edit" | "document" | "combo box" | "spinner")
    );
    let mut named = [&field.name, &field.id].into_iter().flatten();
    plain && !terminal && !field.password && !named.any(|name| names_a_secret(name))
}

/// Where a key went, and whether that was read soon enough to trust.
struct Typed {
    ms: u64,
    place: Place,
    field: Option<Field>,
    late: bool,
}

impl Typed {
    fn secret(&self) -> bool {
        self.late || !may_keep(&self.place, self.field.as_ref())
    }

    /// Names are left out because some apps put the field's content there.
    fn target(&self) -> impl PartialEq {
        let field = self.field.clone().unwrap_or_default();
        (self.place.app.clone(), field.kind, field.id, field.class)
    }
}

/// One run of typing in one field.
struct Run {
    from: Typed,
    text: String,
    secret: bool,
}

struct Recorder<W: Write> {
    out: W,
    run: Option<Run>,
    events: u32,
}

impl<W: Write> Recorder<W> {
    fn new(out: W) -> Self {
        Self {
            out,
            run: None,
            events: 0,
        }
    }

    fn write(&mut self, event: &Event) -> io::Result<()> {
        self.events += 1;
        // One write per line, so a crash leaves only whole events.
        self.out
            .write_all(format!("{}\n", serde_json::to_string(event)?).as_bytes())
    }

    fn event(&mut self, event: &Event) -> io::Result<()> {
        self.flush()?;
        self.write(event)
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(run) = self.run.take() else {
            return Ok(());
        };
        let keep = !run.secret && !looks_secret(&run.text);
        if keep && run.text.is_empty() {
            return Ok(());
        }
        self.write(&Event::Text {
            ms: run.from.ms,
            text: keep.then_some(run.text),
            place: run.from.place,
            field: run.from.field,
        })
    }

    /// The run `typed` belongs to.
    fn run_for(&mut self, typed: Typed) -> io::Result<&mut Run> {
        if self
            .run
            .as_ref()
            .is_some_and(|run| run.from.target() != typed.target())
        {
            self.flush()?;
        }
        let secret = typed.secret();
        let run = self.run.get_or_insert_with(|| Run {
            from: typed,
            text: String::new(),
            secret: false,
        });
        if secret {
            run.secret = true;
            run.text.clear();
        }
        Ok(run)
    }

    fn character(&mut self, c: char, typed: Typed) -> io::Result<()> {
        let run = self.run_for(typed)?;
        if !run.secret {
            run.text.push(c);
        }
        Ok(())
    }

    /// A key that is not text. `character` is set for chords such as Ctrl+C,
    /// whose letter could still be part of a secret.
    fn key(&mut self, keys: Vec<String>, character: bool, typed: Typed) -> io::Result<()> {
        if keys == ["Backspace"] {
            let (ms, place) = (typed.ms, typed.place.clone());
            let run = self.run_for(typed)?;
            if run.secret || run.text.pop().is_some() {
                return Ok(());
            }
            return self.event(&Event::Key { ms, keys, place });
        }
        if character && typed.secret() {
            return self.run_for(typed).map(|_| ());
        }
        self.event(&Event::Key {
            ms: typed.ms,
            keys,
            place: typed.place,
        })
    }
}

fn root() -> Result<PathBuf, String> {
    crate::config::default_config_dir()
        .map(|dir| dir.join("teach"))
        .ok_or("Home directory unavailable".into())
}

pub fn load(dir: &Path) -> io::Result<Vec<Event>> {
    io::BufReader::new(fs::File::open(dir.join(TRACE))?)
        .lines()
        .map(|line| serde_json::from_str(&line?).map_err(io::Error::other))
        .collect()
}

pub fn run(action: &TeachCommand, app: &AppConfig) -> Result<(), String> {
    let root = root()?;
    if app.control.audit_trail
        && let Some(path) = crate::audit::path()
    {
        crate::audit::enable(path);
    }
    match action {
        TeachCommand::Start { name } => {
            if !app.teach.enabled {
                return Err("Teach is off. Set enabled = true under [teach] first.".into());
            }
            let name = name.as_deref().and_then(crate::uia::clean);
            start(&root, name.unwrap_or("Untitled".into()), app)
        }
        TeachCommand::Stop => stop(),
        TeachCommand::List => {
            for (_, dir) in timeline::sessions(&root) {
                let events = load(&dir).unwrap_or_default();
                let name = match events.first() {
                    Some(Event::Start { name, .. }) => name.as_str(),
                    _ => "Unreadable",
                };
                let id = dir.file_name().unwrap_or_default().to_string_lossy();
                println!("{id}  {name} ({} events)", events.len().saturating_sub(1));
            }
            Ok(())
        }
        TeachCommand::Discard { id } => {
            fs::remove_dir_all(root.join(id.to_string())).map_err(|e| e.to_string())?;
            println!("Deleted recording {id}.");
            Ok(())
        }
    }
}

#[cfg(windows)]
fn start(root: &Path, name: String, app: &AppConfig) -> Result<(), String> {
    let _claim = crate::control::claim::DesktopClaim::try_acquire(root)
        .map_err(|_| "Teach is already recording")?;
    let id = Uuid::new_v4();
    let dir = root.join(id.to_string());
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    timeline::prune(root, app.teach.keep_traces.max(1));
    let file = fs::File::create(dir.join(TRACE)).map_err(|e| e.to_string())?;
    let mut recorder = Recorder::new(file);
    recorder
        .event(&Event::Start { version: 1, name })
        .map_err(|e| e.to_string())?;
    crate::audit::record("teach", json!({"state": "start", "id": id}));
    println!("Recording. Hold Esc for a second, or click the red badge, to stop.");
    let limit = std::time::Duration::from_secs(app.teach.max_minutes.max(1) * 60);
    let done = capture::record(recorder, dir, limit).map_err(|e| e.to_string());
    let events = done.as_ref().map_or(0, |events| events.saturating_sub(1));
    crate::audit::record(
        "teach",
        json!({"state": "stop", "id": id, "events": events}),
    );
    done?;
    println!("Saved {events} events as {id}.");
    Ok(())
}

#[cfg(windows)]
fn stop() -> Result<(), String> {
    capture::stop()
        .then_some(())
        .ok_or("Teach is not recording".into())
}

#[cfg(not(windows))]
fn start(_root: &Path, _name: String, _app: &AppConfig) -> Result<(), String> {
    Err("Teach works on Windows only".into())
}

#[cfg(not(windows))]
fn stop() -> Result<(), String> {
    Err("Teach works on Windows only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(kind: &str, name: &str) -> Typed {
        Typed {
            ms: 1,
            place: Place {
                app: Some("notepad.exe".into()),
                ..Default::default()
            },
            field: Some(Field {
                name: Some(name.into()),
                kind: Some(kind.into()),
                ..Default::default()
            }),
            late: false,
        }
    }

    fn record(act: impl FnOnce(&mut Recorder<&mut Vec<u8>>)) -> (Vec<Event>, String) {
        let mut out = Vec::new();
        let mut recorder = Recorder::new(&mut out);
        act(&mut recorder);
        recorder.flush().unwrap();
        let raw = String::from_utf8(out).unwrap();
        let events = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (events, raw)
    }

    fn texts(events: &[Event]) -> Vec<Option<&str>> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Text { text, .. } => Some(text.as_deref()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn typing_is_joined_per_field_with_corrections() {
        let (events, _) = record(|r| {
            for c in "Acmx".chars() {
                r.character(c, typed("edit", "Vendor")).unwrap();
            }
            r.key(vec!["Backspace".into()], false, typed("edit", "Vendor"))
                .unwrap();
            r.character('e', typed("edit", "Vendor")).unwrap();
            r.key(vec!["Tab".into()], false, typed("edit", "Vendor"))
                .unwrap();
            r.character('4', typed("edit", "Amount")).unwrap();
            r.character('b', typed("document", "Body")).unwrap();
        });
        assert_eq!(texts(&events), [Some("Acme"), Some("4"), Some("b")]);
        assert!(matches!(&events[1], Event::Key { keys, .. } if keys == &["Tab"]));
    }

    #[test]
    fn secrets_leave_no_characters() {
        let password = || {
            let mut t = typed("edit", "Vendor");
            t.field.as_mut().unwrap().password = true;
            t
        };
        let late = || Typed {
            late: true,
            ..typed("edit", "Vendor")
        };
        let unknown = || Typed {
            field: None,
            ..typed("edit", "")
        };
        let terminal = || {
            let mut t = typed("document", "Text");
            t.place.app = Some("WindowsTerminal.exe".into());
            t
        };
        let cases: [&dyn Fn() -> Typed; 8] = [
            &password,
            &late,
            &unknown,
            &terminal,
            &|| typed("pane", "Remote desktop"),
            &|| typed("edit", "Card number"),
            &|| typed("edit", "userPin"),
            &|| typed("edit", "Passphrase"),
        ];
        for case in cases {
            let (events, raw) = record(|r| {
                for c in "zqj".chars() {
                    r.character(c, case()).unwrap();
                }
                r.key(vec!["Ctrl".into(), "Q".into()], true, case())
                    .unwrap();
                r.key(vec!["Backspace".into()], false, case()).unwrap();
            });
            assert_eq!(texts(&events), [None], "{raw}");
            assert_eq!(events.len(), 1, "{raw}");
            assert!(!raw.contains("zqj") && !raw.contains('Q'), "{raw}");
        }
    }

    #[test]
    fn one_doubtful_character_drops_the_whole_run() {
        let (events, raw) = record(|r| {
            r.character('z', typed("edit", "Vendor")).unwrap();
            let late = Typed {
                late: true,
                ..typed("edit", "Vendor")
            };
            r.character('q', late).unwrap();
            r.character('j', typed("edit", "Vendor")).unwrap();
        });
        assert_eq!(texts(&events), [None], "{raw}");
        let key = ["sk", "-abc"].concat();
        let (events, raw) = record(|r| {
            for c in key.chars() {
                r.character(c, typed("edit", "Vendor")).unwrap();
            }
        });
        assert_eq!(texts(&events), [None], "{raw}");
    }
}
