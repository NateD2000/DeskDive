//! Fork: step timeline. Before and after frames per step, saved locally and
//! paired with history records into one HTML page per session.
use std::{
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use image::{RgbaImage, codecs::jpeg::JpegEncoder, imageops};
use uuid::Uuid;

use super::{
    HistoryRecord,
    history::{HistoryDescriptor, HistoryPoint},
};

/// Session folders kept on disk; older ones are deleted when a new one starts.
const KEEP_SESSIONS: usize = 30;
const MAX_EDGE: u32 = 1600;

pub fn root() -> Option<PathBuf> {
    crate::config::default_config_dir().map(|dir| dir.join("timeline"))
}

fn frame_name(turn: u64, index: usize, side: &str) -> String {
    format!("{turn}-{index}-{side}.jpg")
}

/// Best effort and off the caller's thread: a failed write never stops a run.
pub fn save_frames(
    session: &str,
    turn: u64,
    index: usize,
    before: Option<Arc<RgbaImage>>,
    after: Option<Arc<RgbaImage>>,
) {
    if cfg!(test) {
        return;
    }
    let (Ok(session), Some(root)) = (Uuid::parse_str(session), root()) else {
        return;
    };
    std::thread::spawn(move || {
        let dir = root.join(session.to_string());
        if !dir.exists() {
            if fs::create_dir_all(&dir).is_err() {
                return;
            }
            prune(&root, KEEP_SESSIONS);
        }
        for (side, frame) in [("before", before), ("after", after)] {
            if let Some(frame) = frame
                && let Err(error) = write_jpeg(&frame, &dir.join(frame_name(turn, index, side)))
            {
                tracing::warn!(%error, "Failed to save timeline frame");
            }
        }
    });
}

/// Opens a saved page in the default browser.
pub fn open_page(page: &Path) {
    #[cfg(windows)]
    let opener = "explorer";
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let opener = "xdg-open";
    // explorer returns 1 even when it opened the page.
    let _ = std::process::Command::new(opener).arg(page).status();
}

pub(crate) fn write_jpeg(frame: &RgbaImage, path: &Path) -> io::Result<()> {
    let (w, h) = frame.dimensions();
    let scale = (f64::from(MAX_EDGE) / f64::from(w.max(h))).min(1.0);
    let small;
    let frame = if scale < 1.0 {
        let nw = ((f64::from(w) * scale).round() as u32).max(1);
        let nh = ((f64::from(h) * scale).round() as u32).max(1);
        small = imageops::resize(frame, nw, nh, imageops::FilterType::Triangle);
        &small
    } else {
        frame
    };
    let rgb = image::DynamicImage::ImageRgba8(frame.clone()).to_rgb8();
    let file = io::BufWriter::new(fs::File::create(path)?);
    JpegEncoder::new_with_quality(file, 70)
        .encode_image(&rgb)
        .map_err(io::Error::other)
}

pub(crate) fn sessions(root: &Path) -> Vec<(std::time::SystemTime, PathBuf)> {
    let mut dirs: Vec<_> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| Uuid::parse_str(&e.file_name().to_string_lossy()).is_ok())
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    dirs
}

pub(crate) fn prune(root: &Path, keep: usize) {
    for (_, dir) in sessions(root).into_iter().skip(keep) {
        let _ = fs::remove_dir_all(dir);
    }
}

/// The newest session folder, for `deskdive timeline` with no id.
pub fn latest(root: &Path) -> Option<Uuid> {
    sessions(root)
        .first()
        .and_then(|(_, dir)| Uuid::parse_str(&dir.file_name()?.to_string_lossy()).ok())
}

fn pct(p: HistoryPoint) -> (f64, f64) {
    let p: crate::desktop::NormPoint = p.into();
    (p.x * 100.0, p.y * 100.0)
}

fn label<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
        .unwrap_or_default()
}

/// Every string in the page comes from enums and numbers, never screen text.
pub fn render(session: Uuid, dir: &Path, records: &[HistoryRecord]) -> String {
    let mut html = String::from(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>DeskDive timeline</title>\
<style>body{font-family:Inter,system-ui,sans-serif;background:#080808;color:#FBFBFB;margin:24px}\
h1{font-size:20px}h2{font-size:15px;color:#D3E4FF;margin-top:28px}\
.step{display:grid;grid-template-columns:180px 1fr 1fr;gap:12px;border-top:1px solid #2E3745;padding:12px 0}\
.meta{font-size:13px;color:#6E7783}.meta b{color:#FBFBFB;font-size:14px}\
.shot{position:relative}.shot img{width:100%;border:1px solid #2E3745;border-radius:4px}\
.dot{position:absolute;width:14px;height:14px;margin:-9px 0 0 -9px;border:2px solid #0063FF;\
border-radius:50%;background:rgba(0,99,255,.35)}.to{border-color:#62FB84}\
.empty{color:#6E7783;font-size:13px}.bad{color:#F86262}</style></head><body>",
    );
    let _ = write!(html, "<h1>Session {session}</h1>");
    let mut turns: Vec<_> = records.iter().filter(|r| r.session_id == session).collect();
    turns.sort_by_key(|r| (r.turn_id, r.timestamp_ms));
    if turns.iter().all(|r| r.steps.steps().is_empty()) {
        html.push_str("<p class=\"empty\">No steps recorded for this session.</p>");
    }
    for record in turns.iter().filter(|r| !r.steps.steps().is_empty()) {
        let _ = write!(
            html,
            "<h2>Turn {} · {} · {:.1}s</h2>",
            record.turn_id,
            label(&record.state),
            record.elapsed_ms as f64 / 1000.0
        );
        for (index, step) in record.steps.steps().iter().enumerate() {
            let outcome = label(&step.disposition);
            let class = if matches!(outcome.as_str(), "failed" | "blocked" | "cancelled") {
                " class=\"bad\""
            } else {
                ""
            };
            let _ = write!(
                html,
                "<div class=\"step\"><div class=\"meta\"><b>{}. {}</b><br><span{class}>{outcome}</span>\
<br>+{:.1}s{}{}</div>",
                index + 1,
                label(&step.action),
                step.offset_ms as f64 / 1000.0,
                if step.confirmed { "<br>confirmed" } else { "" },
                if step.dry_run { "<br>dry run" } else { "" },
            );
            for side in ["before", "after"] {
                let name = frame_name(record.turn_id, index, side);
                if !dir.join(&name).exists() {
                    let _ = write!(html, "<div class=\"empty\">No {side} frame</div>");
                    continue;
                }
                let _ = write!(
                    html,
                    "<div class=\"shot\"><a href=\"{name}\"><img loading=\"lazy\" src=\"{name}\" alt=\"{side}\"></a>"
                );
                if side == "before" {
                    let marks = match step.descriptor {
                        HistoryDescriptor::NonSpatial => vec![],
                        HistoryDescriptor::Point(p) => vec![(pct(p), "")],
                        HistoryDescriptor::Vector { from, to } => {
                            vec![(pct(from), ""), (pct(to), " to")]
                        }
                    };
                    for ((x, y), extra) in marks {
                        let _ = write!(
                            html,
                            "<span class=\"dot{extra}\" style=\"left:{x:.2}%;top:{y:.2}%\"></span>"
                        );
                    }
                }
                html.push_str("</div>");
            }
            html.push_str("</div>");
        }
    }
    html.push_str("</body></html>");
    html
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::history::*;

    #[test]
    fn page_pairs_steps_with_frames_and_marks_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let session = Uuid::new_v4();
        write_jpeg(
            &RgbaImage::new(4000, 10),
            &dir.path().join("2-0-before.jpg"),
        )
        .unwrap();
        let saved = image::open(dir.path().join("2-0-before.jpg")).unwrap();
        assert_eq!(saved.width(), MAX_EDGE);
        let step: HistoryStep = serde_json::from_value(serde_json::json!({
            "version": 1, "action": "click", "descriptor": {"point": [0.25, 0.5]},
            "display_ref": 0, "offset_ms": 1500, "disposition": "applied_unverified",
            "confirmed": true, "dry_run": false
        }))
        .unwrap();
        let record: HistoryRecord = serde_json::from_value(serde_json::json!({
            "timestamp_ms": 1, "session_id": session, "generation_id": 1, "turn_id": 2,
            "state": "ready", "elapsed_ms": 2000, "steps": [step]
        }))
        .unwrap();
        let html = render(session, dir.path(), &[record]);
        assert!(html.contains("1. click"));
        assert!(html.contains("applied unverified"));
        assert!(html.contains("src=\"2-0-before.jpg\""));
        assert!(html.contains("left:25.00%;top:50.00%"));
        assert!(html.contains("No after frame"));
    }

    #[test]
    fn prune_keeps_the_newest_sessions() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..3 {
            fs::create_dir(dir.path().join(Uuid::new_v4().to_string())).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::create_dir(dir.path().join("not-a-session")).unwrap();
        let newest = latest(dir.path()).unwrap();
        prune(dir.path(), 1);
        assert_eq!(sessions(dir.path()).len(), 1);
        assert_eq!(latest(dir.path()), Some(newest));
        assert!(dir.path().join("not-a-session").exists());
    }
}
