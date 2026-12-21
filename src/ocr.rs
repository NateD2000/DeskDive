//! Fork (N3): for apps that report few named controls, reads the words in the
//! active window with the text reader built into Windows, so the brain still
//! gets real positions. Runs on this computer; the pixels go nowhere new.
// shortcut: finds text only, not unlabeled icons; plug in a visual parser if
// icon-only apps turn out to matter.
use std::sync::Arc;

use image::RgbaImage;

use crate::{desktop::Rect, uia::Control};

/// Below this many named controls, an app's own list is not worth much. A bare
/// window already has minimize, maximize and close.
const FEW: usize = 8;
const LIMIT: usize = 80;

/// `DESKDIVE_OCR=0` turns it off.
pub fn needed(controls: &[Control]) -> bool {
    controls.len() < FEW && std::env::var("DESKDIVE_OCR").as_deref() != Ok("0")
}

struct Word {
    text: String,
    /// Left, top, width, height in pixels of the reading area.
    at: [f32; 4],
}

/// Splits a line at wide gaps, so "File  Edit  View" becomes three targets.
fn phrases(words: Vec<Word>) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();
    for word in words {
        let [x, y, w, h] = word.at;
        match out.last_mut() {
            Some(Word { text, at }) if x - (at[0] + at[2]) < at[3].max(h) * 0.7 => {
                let (right, bottom) = ((at[0] + at[2]).max(x + w), (at[1] + at[3]).max(y + h));
                at[0] = at[0].min(x);
                at[1] = at[1].min(y);
                at[2] = right - at[0];
                at[3] = bottom - at[1];
                text.push(' ');
                text.push_str(&word.text);
            }
            _ => out.push(word),
        }
    }
    out
}

/// The window's pixels inside a `size` frame that shows `screen`.
fn area(window: Option<Rect>, screen: Rect, size: (u32, u32)) -> Option<Rect> {
    let Some(r) = window else {
        return Some(Rect {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        });
    };
    let sx = size.0 as f32 / screen.width.max(1) as f32;
    let sy = size.1 as f32 / screen.height.max(1) as f32;
    let cut = |v: i64, scale: f32, max: u32| (v as f32 * scale).clamp(0., max as f32) as u32;
    let (left, top) = (
        i64::from(r.x) - i64::from(screen.x),
        i64::from(r.y) - i64::from(screen.y),
    );
    let (x, y) = (cut(left, sx, size.0), cut(top, sy, size.1));
    let width = cut(left + i64::from(r.width), sx, size.0) - x;
    let height = cut(top + i64::from(r.height), sy, size.1) - y;
    (width > 0 && height > 0).then_some(Rect {
        x: x as i32,
        y: y as i32,
        width,
        height,
    })
}

/// Text in the active window, as controls of type "text".
pub fn read(frame: &Arc<RgbaImage>, screen: Rect, window: Option<Rect>) -> Vec<Control> {
    let size = frame.dimensions();
    let Some(area) = area(window, screen, size) else {
        return Vec::new();
    };
    let view = image::imageops::crop_imm(
        frame.as_ref(),
        area.x as u32,
        area.y as u32,
        area.width,
        area.height,
    );
    let gray = image::imageops::grayscale(&*view);
    let lines = lines(&gray).unwrap_or_else(|error| {
        tracing::debug!(%error, "Windows text reading unavailable");
        Vec::new()
    });
    lines
        .into_iter()
        .flat_map(phrases)
        .filter_map(|word| {
            let [x, y, w, h] = word.at;
            Some(Control {
                name: crate::uia::clean(&word.text)?,
                kind: "text",
                at: (
                    (area.x as f32 + x + w / 2.) / size.0 as f32,
                    (area.y as f32 + y + h / 2.) / size.1 as f32,
                ),
            })
        })
        .take(LIMIT)
        .collect()
}

#[cfg(not(windows))]
fn lines(_gray: &image::GrayImage) -> Result<Vec<Vec<Word>>, String> {
    Ok(Vec::new())
}

#[cfg(windows)]
fn lines(gray: &image::GrayImage) -> windows::core::Result<Vec<Vec<Word>>> {
    use windows::{
        Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
        Media::Ocr::OcrEngine,
        Storage::Streams::DataWriter,
    };
    if gray.width().max(gray.height()) > OcrEngine::MaxImageDimension()? {
        return Ok(Vec::new());
    }
    let writer = DataWriter::new()?;
    writer.WriteBytes(gray.as_raw())?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &writer.DetachBuffer()?,
        BitmapPixelFormat::Gray8,
        gray.width() as i32,
        gray.height() as i32,
    )?;
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()?;
    let mut out = Vec::new();
    for line in engine.RecognizeAsync(&bitmap)?.join()?.Lines()? {
        let mut words = Vec::new();
        for word in line.Words()? {
            let r = word.BoundingRect()?;
            words.push(Word {
                text: String::from_utf16_lossy(&word.Text()?),
                at: [r.X, r.Y, r.Width, r.Height],
            });
        }
        out.push(words);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, x: f32) -> Word {
        Word {
            text: text.into(),
            at: [x, 10., 40., 20.],
        }
    }

    #[test]
    fn wide_gaps_make_separate_targets() {
        let found = phrases(vec![word("Save", 0.), word("as", 46.), word("Edit", 130.)]);
        let found: Vec<_> = found.iter().map(|w| (w.text.as_str(), w.at)).collect();
        assert_eq!(
            found,
            [
                ("Save as", [0., 10., 86., 20.]),
                ("Edit", [130., 10., 40., 20.])
            ]
        );
    }

    #[test]
    fn the_reading_area_is_the_window_clipped_to_a_scaled_frame() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let screen = rect(-1000, 0, 1000, 500);
        assert_eq!(
            area(Some(rect(-1100, 100, 300, 100)), screen, (2000, 1000)),
            Some(rect(0, 200, 400, 200))
        );
        assert_eq!(area(Some(rect(10, 0, 50, 50)), screen, (2000, 1000)), None);
        assert_eq!(area(None, screen, (20, 10)), Some(rect(0, 0, 20, 10)));
    }

    #[test]
    #[ignore = "reads the image named by DESKDIVE_OCR_IMAGE"]
    fn live_reads_an_image() {
        let path = std::env::var("DESKDIVE_OCR_IMAGE").unwrap();
        let frame = Arc::new(image::open(path).unwrap().to_rgba8());
        let screen = Rect {
            x: 0,
            y: 0,
            width: frame.width(),
            height: frame.height(),
        };
        let start = std::time::Instant::now();
        let found = read(&frame, screen, None);
        println!("{:?}", start.elapsed());
        for c in &found {
            println!(
                "{} @ {:.0},{:.0}",
                c.name,
                c.at.0 * screen.width as f32,
                c.at.1 * screen.height as f32
            );
        }
        assert!(!found.is_empty());
    }
}
