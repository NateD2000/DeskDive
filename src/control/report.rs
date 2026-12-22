//! Fork (O12): one line per request in reports.jsonl, and a weekly summary of
//! where requests struggled and which ones keep coming back. Local only.
use std::{
    fmt::Write as _,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{CommandOutcome, experience};
use crate::telemetry::history::{HistoryDisposition, HistoryStep};

static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

const MAX_TEXT: usize = 200;
const DAY_MS: u64 = 86_400_000;
/// Older lines are dropped when a new one is written.
const KEEP_DAYS: u64 = 90;

pub fn enable(file: Option<PathBuf>) {
    *FILE.lock().unwrap() = file;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub ms: u64,
    pub request: String,
    pub outcome: CommandOutcome,
    pub seconds: u64,
    pub steps: usize,
    /// Steps that failed or were blocked.
    pub trouble: usize,
    pub confirms: usize,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The numbers of a turn, before the owner hands its steps to the history file.
pub(super) fn count(steps: &[HistoryStep]) -> (usize, usize, usize) {
    use HistoryDisposition::{Blocked, Failed};
    let trouble = |s: &&HistoryStep| matches!(s.disposition, Blocked | Failed);
    (
        steps.len(),
        steps.iter().filter(trouble).count(),
        steps.iter().filter(|s| s.confirmed).count(),
    )
}

pub(super) fn save(
    request: &str,
    outcome: CommandOutcome,
    seconds: u64,
    (steps, trouble, confirms): (usize, usize, usize),
) {
    let Some(path) = FILE.lock().unwrap().clone() else {
        return;
    };
    let request = if experience::sensitive(request) {
        "(hidden)".into()
    } else {
        // Control characters could disguise a line in the terminal.
        let clean = request.chars().filter(|c| !c.is_control());
        clean.take(MAX_TEXT).collect()
    };
    let report = Report {
        ms: now_ms(),
        request,
        outcome,
        seconds,
        steps,
        trouble,
        confirms,
    };
    if let Err(error) = append(&path, &report) {
        tracing::warn!(%error, "Could not save the report");
    }
}

fn append(path: &Path, report: &Report) -> std::io::Result<()> {
    let all = read(path);
    let oldest = report.ms.saturating_sub(KEEP_DAYS * DAY_MS);
    let line = serde_json::to_string(report)? + "\n";
    if all.first().is_some_and(|first| first.ms < oldest) {
        let mut text = String::new();
        for kept in all.iter().filter(|r| r.ms >= oldest) {
            text += &(serde_json::to_string(kept)? + "\n");
        }
        return std::fs::write(path, text + &line);
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

pub fn read(path: &Path) -> Vec<Report> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The start of the last `days`, or of this week. Weeks start on Monday.
pub fn since(days: Option<u64>) -> u64 {
    let now = now_ms();
    if let Some(days) = days {
        return now.saturating_sub(days.saturating_mul(DAY_MS));
    }
    #[cfg(windows)]
    let (weekday, minute) = {
        let now = super::saved::now();
        (now.weekday as u64, u64::from(now.minute))
    };
    // 1 January 1970 was a Thursday.
    #[cfg(not(windows))]
    let (weekday, minute) = ((now / DAY_MS + 4) % 7, now % DAY_MS / 60_000);
    now.saturating_sub((weekday + 6) % 7 * DAY_MS + (minute + 1) * 60_000)
}

fn ended(outcome: CommandOutcome) -> &'static str {
    match outcome {
        CommandOutcome::Completed => "finished",
        CommandOutcome::AppliedUnverified => "finished, not checked",
        CommandOutcome::Planned => "planned only",
        CommandOutcome::Cancelled => "interrupted",
        CommandOutcome::Failed => "failed",
        CommandOutcome::Stopped => "stopped",
    }
}

fn went_well(report: &Report) -> bool {
    use CommandOutcome::{AppliedUnverified, Completed};
    matches!(report.outcome, Completed | AppliedUnverified) && report.trouble == 0
}

fn line(report: &Report) -> String {
    let Report {
        request,
        outcome,
        seconds,
        steps,
        trouble,
        confirms,
        ..
    } = report;
    let mut text = format!("{request}: {}, {seconds} s, steps {steps}", ended(*outcome));
    if *trouble > 0 {
        let _ = write!(text, ", steps with trouble {trouble}");
    }
    if *confirms > 0 {
        let _ = write!(text, ", confirms {confirms}");
    }
    text
}

/// Groups close requests, most repeated first. Each group is named by its
/// newest request.
fn repeats(reports: &[&Report]) -> Vec<(String, usize, u64)> {
    let mut groups: Vec<(String, usize, u64)> = Vec::new();
    for report in reports.iter().rev().filter(|r| r.request != "(hidden)") {
        let same = groups
            .iter_mut()
            .find(|(name, ..)| experience::likeness(name, &report.request) >= experience::SIMILAR);
        if let Some((_, times, seconds)) = same {
            *times += 1;
            *seconds += report.seconds;
        } else {
            groups.push((report.request.clone(), 1, report.seconds));
        }
    }
    groups.retain(|(_, times, _)| *times > 1);
    groups.sort_by_key(|(_, times, seconds)| std::cmp::Reverse((*times, *seconds)));
    groups
}

pub fn summary(all: &[Report], since: u64) -> String {
    let reports: Vec<&Report> = all.iter().filter(|r| r.ms >= since).collect();
    if reports.is_empty() {
        return "No requests in this period.\n".into();
    }
    let well = reports.iter().filter(|r| went_well(r)).count();
    let mut text = format!("Requests: {}. Without trouble: {well}.\n", reports.len());
    let struggled: Vec<_> = reports.iter().rev().filter(|r| !went_well(r)).collect();
    if !struggled.is_empty() {
        text += "\nWhere it struggled, newest first:\n";
        for report in struggled.iter().take(10) {
            let _ = writeln!(text, "  {}", line(report));
        }
    }
    let repeats = repeats(&reports);
    if !repeats.is_empty() {
        text += "\nAsked more than once. Good ones to save with deskdive task save:\n";
        for (n, (request, times, seconds)) in repeats.iter().take(5).enumerate() {
            let _ = writeln!(
                text,
                "  {}. {request}: {times} times, {seconds} s in total",
                n + 1
            );
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(ms: u64, request: &str, outcome: CommandOutcome, trouble: usize) -> Report {
        Report {
            ms,
            request: request.into(),
            outcome,
            seconds: 10,
            steps: 3,
            trouble,
            confirms: 0,
        }
    }

    #[test]
    fn the_summary_ranks_repeats_and_lists_trouble() {
        use CommandOutcome::*;
        let all = [
            report(1, "too old", Failed, 1),
            report(10, "open my inbox", Completed, 0),
            report(11, "rename the photos folder", Failed, 2),
            report(12, "please open inbox", AppliedUnverified, 0),
            report(13, "close notepad window", Completed, 0),
        ];
        let text = summary(&all, 5);
        assert!(
            text.starts_with("Requests: 4. Without trouble: 3."),
            "{text}"
        );
        assert!(
            text.contains("rename the photos folder: failed, 10 s, steps 3, steps with trouble 2")
        );
        assert!(
            text.contains("1. please open inbox: 2 times, 20 s in total"),
            "{text}"
        );
        assert!(!text.contains("too old") && !text.contains("2. "), "{text}");
        assert_eq!(summary(&all, 50), "No requests in this period.\n");
    }

    #[test]
    fn old_lines_are_dropped_and_this_week_is_at_most_a_week() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reports.jsonl");
        let late = KEEP_DAYS * DAY_MS + 10;
        for ms in [1, 100, late] {
            append(&path, &report(ms, "a b", CommandOutcome::Completed, 0)).unwrap();
        }
        let kept: Vec<u64> = read(&path).iter().map(|r| r.ms).collect();
        assert_eq!(kept, [100, late]);
        let now = now_ms();
        assert!((now - since(None)) <= 7 * DAY_MS + 60_000);
        // `since` reads the clock again, so it can land a little later.
        assert!((2 * DAY_MS - 60_000..=2 * DAY_MS).contains(&(now - since(Some(2)))));
    }
}
