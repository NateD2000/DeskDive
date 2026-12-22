//! Fork (B9): requests saved under a name, and optionally a time. "run <name>"
//! in the bar starts one. The timer lives inside `deskdive run`, so no other
//! program gets a way to give DeskDive commands. A saved task is an ordinary
//! request: the usual checks and Confirm rules apply to every step.
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// A task that could not start this long after its time waits for the next one.
const LATE_MINUTES: u32 = 30;
/// Nobody may be in the middle of something when the pointer starts to move.
#[cfg(windows)]
const IDLE_MS: u32 = 60_000;
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

pub fn enable(file: Option<PathBuf>) {
    *FILE.lock().unwrap() = file;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub request: String,
    /// "daily 09:00", "weekdays 08:30" or "mon,thu 17:00".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// The day it last started by itself, so a restart does not repeat it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<String>,
}

pub type Tasks = BTreeMap<String, Task>;

/// Local time. `weekday` counts from Sunday, as Windows does.
#[derive(Clone, Debug, PartialEq)]
pub struct Now {
    pub date: String,
    pub weekday: usize,
    pub minute: u32,
}

/// Lower-case words, so "Morning mail!" and "morning mail" are one name.
fn key(name: &str) -> String {
    let words: Vec<String> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.join(" ")
}

/// The weekdays and the minute of the day in `at`.
fn parse(at: &str) -> Result<(Vec<usize>, u32), String> {
    let help = || "Write the time as \"daily 09:00\", \"weekdays 08:30\" or \"mon,thu 17:00\"";
    let at = at.trim().to_lowercase();
    let (days, time) = at.split_once(' ').ok_or_else(help)?;
    let days = match days {
        "daily" => (0..7).collect(),
        "weekdays" => (1..6).collect(),
        list => list
            .split(',')
            .map(|day| DAYS.iter().position(|d| *d == day).ok_or_else(help))
            .collect::<Result<_, _>>()?,
    };
    let (hour, minute) = time.trim().split_once(':').ok_or_else(help)?;
    let part = |text: &str, limit: u32| {
        text.parse::<u32>()
            .ok()
            .filter(|n| *n < limit && text.len() <= 2)
            .ok_or_else(help)
    };
    Ok((days, part(hour, 24)? * 60 + part(minute, 60)?))
}

pub fn load(file: &Path) -> Result<Tasks, String> {
    match fs::read_to_string(file) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("tasks.json: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Tasks::new()),
        Err(e) => Err(format!("tasks.json: {e}")),
    }
}

fn store(file: &Path, tasks: &Tasks) -> Result<(), String> {
    let text = serde_json::to_string_pretty(tasks).map_err(|e| e.to_string())?;
    // Renamed into place, so a crash never leaves half a file.
    let part = file.with_extension("json.part");
    fs::write(&part, text)
        .and_then(|()| fs::rename(&part, file))
        .map_err(|e| format!("tasks.json: {e}"))
}

/// Saves a task and returns the name to say.
pub fn save(file: &Path, name: &str, request: &str, at: Option<&str>) -> Result<String, String> {
    let name = key(name);
    let request = request.trim();
    if name.is_empty() || request.is_empty() || request.chars().count() > 2000 {
        return Err("A task needs a name and a request of up to 2000 characters".into());
    }
    if request.chars().any(char::is_control) {
        return Err("A request can't contain line breaks or tabs".into());
    }
    if crate::config::memory::contains_sensitive_memory(request) {
        return Err("That looks like it holds a password or key, so it was not saved".into());
    }
    if let Some(at) = at {
        parse(at)?;
    }
    let mut tasks = load(file)?;
    let task = Task {
        request: request.into(),
        at: at.map(|at| at.trim().to_lowercase()),
        last: None,
    };
    tasks.insert(name.clone(), task);
    store(file, &tasks)?;
    Ok(name)
}

pub fn delete(file: &Path, name: &str) -> Result<String, String> {
    let name = key(name);
    let mut tasks = load(file)?;
    tasks
        .remove(&name)
        .ok_or("There is no task with that name. See deskdive task list")?;
    store(file, &tasks)?;
    Ok(name)
}

fn asked(text: &str, tasks: &Tasks) -> Option<String> {
    let said = key(text);
    let task = tasks.get(said.strip_prefix("run ")?)?;
    Some(task.request.clone())
}

/// The saved request when `text` is "run <name>".
pub(crate) fn expand(text: &str) -> Option<String> {
    let file = FILE.lock().unwrap().clone()?;
    asked(text, &load(&file).ok()?)
}

/// The requests in "queue: open mail; run backup" (B10). None when `text` is
/// an ordinary request, or the switch is off.
pub(crate) fn queue(text: &str) -> Option<Vec<String>> {
    FILE.lock().unwrap().as_ref()?;
    let items = split(text)?;
    Some(
        items
            .into_iter()
            .map(|item| expand(&item).unwrap_or(item))
            .collect(),
    )
}

fn split(text: &str) -> Option<Vec<String>> {
    let text = text.trim();
    let word = text.get(..5)?;
    let rest = text.get(5..)?;
    if !word.eq_ignore_ascii_case("queue") || !rest.starts_with([':', ',', ' ']) {
        return None;
    }
    let rest = rest.trim_start_matches([':', ',', ' ']);
    let items: Vec<String> = rest
        .split(';')
        .map(str::trim)
        .filter(|item| item.chars().any(char::is_alphanumeric))
        .map(str::to_owned)
        .collect();
    (items.len() > 1).then_some(items)
}

/// The first task whose time has come today and that has not started yet.
fn due(tasks: &Tasks, now: &Now) -> Option<String> {
    let ready = |task: &Task| {
        let Some(Ok((days, minute))) = task.at.as_deref().map(parse) else {
            return false;
        };
        days.contains(&now.weekday)
            && (minute..minute + LATE_MINUTES).contains(&now.minute)
            && task.last.as_deref() != Some(&now.date)
    };
    let found = tasks.iter().find(|(_, task)| ready(task));
    found.map(|(name, _)| name.clone())
}

/// Takes the task that is due, marking it first so that it can't start twice.
pub fn take(file: &Path, now: &Now) -> Result<Option<(String, String)>, String> {
    let mut tasks = load(file)?;
    let Some(name) = due(&tasks, now) else {
        return Ok(None);
    };
    let task = tasks.get_mut(&name).expect("due returns a saved name");
    task.last = Some(now.date.clone());
    let request = task.request.clone();
    store(file, &tasks)?;
    Ok(Some((name, request)))
}

#[cfg(windows)]
pub(super) fn now() -> Now {
    // SAFETY: The call only fills in the struct.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        t
    };
    Now {
        date: format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay),
        weekday: t.wDayOfWeek.into(),
        minute: u32::from(t.wHour) * 60 + u32::from(t.wMinute),
    }
}

#[cfg(windows)]
fn idle() -> bool {
    use windows_sys::Win32::{
        System::SystemInformation::GetTickCount,
        UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
    };
    let mut last = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `last` is a valid struct with its size set.
    unsafe {
        GetLastInputInfo(&mut last) != 0 && GetTickCount().wrapping_sub(last.dwTime) >= IDLE_MS
    }
}

/// Starts tasks at their times until the session ends.
#[cfg(windows)]
pub fn spawn(control: super::ControlHandle) {
    use super::SessionState::{Listening, Ready};
    let Some(file) = FILE.lock().unwrap().clone() else {
        return;
    };
    tokio::spawn(async move {
        let mut told = None;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            let Ok(status) = control.status().await else {
                return;
            };
            // Paused stays paused: only a person resumes it.
            if !matches!(status.state, Ready | Listening) || !idle() {
                continue;
            }
            match take(&file, &now()) {
                Ok(Some((name, request))) => {
                    crate::audit::record("saved_task", serde_json::json!({"started": name}));
                    eprintln!("Starting the saved task {name}.");
                    if let Err(error) = control.command(request).await {
                        eprintln!("The saved task {name} did not start: {error}");
                    }
                }
                Ok(None) => told = None,
                Err(error) => {
                    if told.as_ref() != Some(&error) {
                        eprintln!("{error}");
                    }
                    told = Some(error);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(date: &str, weekday: usize, minute: u32) -> Now {
        Now {
            date: date.into(),
            weekday,
            minute,
        }
    }

    #[test]
    fn a_task_starts_once_on_its_days_and_not_long_after() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tasks.json");
        save(
            &file,
            "Morning Mail",
            "Open my inbox",
            Some("Weekdays 08:30"),
        )
        .unwrap();
        let minute = 8 * 60 + 30;
        let take = |now: Now| take(&file, &now).unwrap().map(|(name, _)| name);
        assert_eq!(take(at("d1", 1, minute - 1)), None);
        assert_eq!(take(at("d0", 0, minute)), None, "Sunday");
        assert_eq!(take(at("d1", 1, minute + LATE_MINUTES)), None, "too late");
        assert_eq!(
            take(at("d1", 1, minute + 5)).as_deref(),
            Some("morning mail")
        );
        assert_eq!(take(at("d1", 1, minute + 6)), None, "already started");
        assert!(take(at("d2", 2, minute)).is_some());
        delete(&file, "morning mail").unwrap();
        assert_eq!(take(at("d3", 3, minute)), None);
    }

    #[test]
    fn times_and_secrets_are_checked_before_saving() {
        assert_eq!(parse("mon,thu 17:05"), Ok((vec![1, 4], 1025)));
        assert_eq!(parse("daily 00:00").unwrap().0.len(), 7);
        for bad in [
            "",
            "09:00",
            "daily",
            "daily 24:00",
            "daily 9:60",
            "noday 09:00",
            "daily +9:00x",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tasks.json");
        let key = ["log in with password: hunter", "2hunter2"].concat();
        for (name, request, when) in [
            ("", "Open mail", None),
            ("mail", " ", None),
            ("mail", "Open\nmail", None),
            ("mail", key.as_str(), None),
            ("mail", "Open mail", Some("later")),
        ] {
            assert!(save(&file, name, request, when).is_err(), "{request:?}");
        }
        assert!(!file.exists());
    }

    #[test]
    fn a_queue_needs_its_word_and_two_requests() {
        let items = split("Queue: open mail; run backup;").unwrap();
        assert_eq!(items, ["open mail", "run backup"]);
        assert_eq!(split("queue a; b; c").unwrap().len(), 3);
        for other in [
            "queue",
            "queue: open mail",
            "queued; b",
            "open a; b",
            "ünï; b",
        ] {
            assert_eq!(split(other), None, "{other:?}");
        }
    }

    #[test]
    fn only_run_and_an_exact_name_is_a_saved_task() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tasks.json");
        save(&file, "backup", "Copy my photos to the drive", None).unwrap();
        let tasks = load(&file).unwrap();
        assert_eq!(
            asked("Run backup.", &tasks).as_deref(),
            Some("Copy my photos to the drive")
        );
        for other in [
            "backup",
            "run backup of my photos",
            "run",
            "please run backup",
        ] {
            assert_eq!(asked(other, &tasks), None, "{other:?}");
        }
    }
}
