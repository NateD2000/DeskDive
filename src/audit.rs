//! Fork (N1): an append-only log of commands, model requests, approvals and
//! actions. Each line is `<sha256 of the JSON> <JSON>`, and the JSON carries the
//! previous line's hash, so an edited, removed or reordered line breaks the
//! chain. Only metadata is logged: never screen text, typed text or prompts.
// shortcut: the chain has no secret or off-machine anchor, so cutting lines off
// the end, or recomputing every hash, goes unnoticed; publish the last hash to
// the phone approval relay once that exists. One file, never rotated.
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const START: &str = "start";
/// Longer than any line this module writes.
const TAIL: u64 = 16 * 1024;

static LOG: OnceLock<PathBuf> = OnceLock::new();

pub fn path() -> Option<PathBuf> {
    crate::config::default_config_dir().map(|dir| dir.join("audit.log"))
}

/// Turns logging on for this process.
pub fn enable(path: PathBuf) {
    let _ = LOG.set(path);
}

/// Does nothing until `enable`. A failed write is reported but never stops a run.
pub fn record(kind: &str, data: Value) {
    if let Some(path) = LOG.get()
        && let Err(error) = append(path, kind, data)
    {
        tracing::warn!(%error, "Failed to write the audit log");
    }
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The file lock keeps the chain intact when two DeskDive processes write.
fn append(path: &Path, kind: &str, data: Value) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    file.lock()?;
    let prev = last_hash(&mut file)?;
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis() as u64;
    let entry = json!({"timestamp_ms": ms, "kind": kind, "data": data, "prev": prev}).to_string();
    // Closing the file releases the lock.
    file.write_all(format!("{} {entry}\n", digest(entry.as_bytes())).as_bytes())
}

fn last_hash(file: &mut File) -> io::Result<String> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(START.into());
    }
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let tail = String::from_utf8_lossy(&tail);
    let line = tail.trim_end().rsplit('\n').next().unwrap_or_default();
    Ok(line.split(' ').next().unwrap_or_default().to_owned())
}

/// The entries, or the number of the first line that breaks the chain.
fn check(text: &str) -> Result<Vec<&str>, usize> {
    let mut prev = START.to_owned();
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let linked = line.split_once(' ').filter(|(hash, entry)| {
            digest(entry.as_bytes()) == *hash
                && serde_json::from_str::<Value>(entry).is_ok_and(|v| v["prev"] == prev.as_str())
        });
        let (hash, entry) = linked.ok_or(index + 1)?;
        prev = hash.to_owned();
        entries.push(entry);
    }
    Ok(entries)
}

/// `deskdive audit`: checks the whole chain, then prints the newest entries.
pub fn show(path: &Path, last: usize) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => {
            "No audit log yet. Set control.audit_trail = true and run a task.".into()
        }
        _ => error.to_string(),
    })?;
    let entries = check(&text).map_err(|line| {
        format!(
            "Audit log check FAILED at line {line} of {}: it was changed, removed or damaged there.",
            path.display()
        )
    })?;
    for entry in &entries[entries.len().saturating_sub(last)..] {
        println!("{entry}");
    }
    println!("OK: {} entries, chain intact.", entries.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_edited_or_removed_line_breaks_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        for n in 0..4 {
            append(&path, "action", json!({"n": n})).unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(check(&text).unwrap().len(), 4);

        assert_eq!(check(&text.replace("\"n\":1", "\"n\":9")), Err(2));
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(check(&[lines[0], lines[2], lines[3]].join("\n")), Err(2));
        assert_eq!(check(&lines[1..].join("\n")), Err(1));
    }

    #[test]
    fn parallel_writers_keep_one_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..10 {
                        append(&path, "action", Value::Null).unwrap();
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(check(&text).unwrap().len(), 40);
    }
}
