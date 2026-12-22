//! Fork (O8): apps the user marked private are blacked out of every screen
//! image as it is taken, so neither a model, a phone nor a saved frame gets
//! them. When in doubt this hides too much: a window that may be see-through
//! does not uncover a private one behind it.
use std::{io, sync::RwLock};

use windows_sys::Win32::{Foundation::*, UI::WindowsAndMessaging::*};

use super::{Rect, RgbaImage, focus, rect, visible_window_rect, window_class};

/// Lower case, without ".exe".
static APPS: RwLock<Vec<String>> = RwLock::new(Vec::new());

pub(crate) fn hide(apps: &[String]) {
    let clean = |app: &String| {
        let app = app.trim().to_lowercase();
        app.strip_suffix(".exe").unwrap_or(&app).to_owned()
    };
    // An empty name would match every title.
    *APPS.write().unwrap() = apps.iter().map(clean).filter(|a| !a.is_empty()).collect();
}

struct Shown {
    area: Rect,
    private: bool,
    /// Surely hides what is behind it.
    solid: bool,
}

fn matches(apps: &[String], title: &str, program: &str, class: &str) -> bool {
    let (title, program) = (title.to_lowercase(), program.to_lowercase());
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    apps.iter()
        .any(|app| title.contains(app) || program == app || class.eq_ignore_ascii_case(app))
}

unsafe fn title(window: HWND) -> String {
    unsafe {
        let mut text = vec![0; GetWindowTextLengthW(window).max(0) as usize + 1];
        let len = GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32);
        String::from_utf16_lossy(&text[..len.max(0) as usize])
    }
}

/// Whether the window, or the one a menu or dialog belongs to, is private.
pub(crate) fn is_private(window: HWND) -> bool {
    let apps = APPS.read().unwrap();
    if apps.is_empty() || window.is_null() {
        return false;
    }
    let owner = unsafe { GetAncestor(window, GA_ROOTOWNER) };
    [window, owner].into_iter().any(|w| {
        !w.is_null()
            && matches(
                &apps,
                &unsafe { title(w) },
                &focus::window_process_name(w).unwrap_or_default(),
                &window_class(w).unwrap_or_default(),
            )
    })
}

pub(crate) fn foreground_is_private() -> bool {
    is_private(unsafe { GetForegroundWindow() })
}

/// Programs that draw like a see-through window, though their normal windows
/// are not. Without these a private app would black out the browser in front.
const OPAQUE: &[&str] = &[
    "beeper.exe",
    "brave.exe",
    "chrome.exe",
    "claude.exe",
    "code.exe",
    "msedge.exe",
    "slack.exe",
];

fn is_solid(window: HWND) -> bool {
    let (style, extra) = unsafe {
        (
            GetWindowLongPtrW(window, GWL_STYLE) as u32,
            GetWindowLongPtrW(window, GWL_EXSTYLE) as u32,
        )
    };
    if extra & WS_EX_TRANSPARENT != 0 {
        return false;
    }
    if extra & WS_EX_LAYERED != 0 {
        let (mut alpha, mut flags) = (0, 0);
        let known = unsafe {
            GetLayeredWindowAttributes(window, std::ptr::null_mut(), &mut alpha, &mut flags)
        };
        if known == 0 || flags != LWA_ALPHA || alpha != 255 {
            return false;
        }
    }
    extra & WS_EX_NOREDIRECTIONBITMAP == 0
        || style & WS_CAPTION == WS_CAPTION
            && focus::window_process_name(window)
                .is_some_and(|name| OPAQUE.contains(&name.to_lowercase().as_str()))
}

/// Every window on the screen, front to back.
fn windows() -> io::Result<Vec<Shown>> {
    unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> i32 {
        unsafe {
            if IsWindowVisible(window) == 0
                || IsIconic(window) != 0
                || focus::is_window_cloaked(window)
            {
                return 1;
            }
            if let Some(area) = visible_window_rect(window) {
                (*(data as *mut Vec<Shown>)).push(Shown {
                    area: rect(area),
                    private: is_private(window),
                    solid: is_solid(window),
                });
            }
        }
        1
    }
    let mut shown = Vec::new();
    if unsafe { EnumWindows(Some(collect), (&raw mut shown) as LPARAM) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(shown)
}

/// Marks the pixels of `bounds` where a private window may show.
fn mark(windows: &[Shown], bounds: Rect, hidden: &mut [bool]) {
    let mut now = vec![false; hidden.len()];
    let (width, height) = (i64::from(bounds.width), i64::from(bounds.height));
    for window in windows.iter().rev().filter(|w| w.private || w.solid) {
        let left = i64::from(window.area.x) - i64::from(bounds.x);
        let top = i64::from(window.area.y) - i64::from(bounds.y);
        let right = (left + i64::from(window.area.width)).clamp(0, width);
        let bottom = (top + i64::from(window.area.height)).clamp(0, height);
        let (left, top) = (left.clamp(0, width), top.clamp(0, height));
        for y in top..bottom {
            now[(y * width + left) as usize..(y * width + right) as usize].fill(window.private);
        }
    }
    for (hidden, now) in hidden.iter_mut().zip(now) {
        *hidden |= now;
    }
}

/// Takes a picture with `shoot` and blacks out private windows. If the windows
/// can't be listed there is no picture.
pub(super) fn capture(
    bounds: Rect,
    shoot: impl FnOnce() -> io::Result<RgbaImage>,
) -> io::Result<RgbaImage> {
    if APPS.read().unwrap().is_empty() {
        return shoot();
    }
    let mut hidden = vec![false; bounds.width as usize * bounds.height as usize];
    // Before and after, in case a window moves or changes title in between.
    mark(&windows()?, bounds, &mut hidden);
    let mut image = shoot()?;
    mark(&windows()?, bounds, &mut hidden);
    for (pixel, hidden) in image.pixels_mut().zip(hidden) {
        if hidden {
            pixel.0 = [0, 0, 0, 255];
        }
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn names_match_programs_and_titles() {
        let apps = ["chase".to_owned(), "olk".to_owned()];
        assert!(matches(&apps, "Accounts - Chase - Edge", "msedge.exe", ""));
        assert!(matches(&apps, "", "OLK.exe", ""));
        assert!(!matches(&apps, "Notes", "folk.exe", "Window"));
    }

    #[test]
    fn a_private_window_shows_only_behind_a_solid_one() {
        let shown = |area, private, solid| Shown {
            area,
            private,
            solid,
        };
        let bounds = at(-2, 0, 6, 1);
        let marked = |windows: &[Shown]| {
            let mut hidden = vec![false; 6];
            mark(windows, bounds, &mut hidden);
            hidden.iter().map(|h| u8::from(*h)).collect::<Vec<_>>()
        };
        let private = || shown(at(-9, -5, 11, 20), true, true);
        assert_eq!(marked(&[private()]), [1, 1, 1, 1, 0, 0]);
        let front = |solid| shown(at(-1, 0, 2, 1), false, solid);
        assert_eq!(marked(&[front(true), private()]), [1, 0, 0, 1, 0, 0]);
        assert_eq!(marked(&[front(false), private()]), [1, 1, 1, 1, 0, 0]);
        assert_eq!(marked(&[private(), front(true)]), [1, 1, 1, 1, 0, 0]);
    }

    #[test]
    fn a_real_private_window_is_black_in_the_picture() {
        use windows_sys::{Win32::Graphics::Gdi::UpdateWindow, core::w};
        let _pixels = super::super::gdi::PhysicalPixels::enter().unwrap();
        // White, 40 by 40, in front of everything for a moment.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                w!("STATIC"),
                w!("DeskDive privacy test 7Q"),
                WS_POPUP | WS_VISIBLE,
                60,
                60,
                40,
                40,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!window.is_null());
        unsafe { UpdateWindow(window) };
        std::thread::sleep(std::time::Duration::from_millis(200));
        let shoot = || super::super::gdi::Dib::capture(at(70, 70, 10, 10)).unwrap();
        let plain = shoot();
        hide(&["privacy TEST 7q".to_owned()]);
        let hidden = shoot();
        let private = is_private(window);
        let mut solid = vec![is_solid(window)];
        for alpha in [255, 100] {
            unsafe {
                let extra = GetWindowLongPtrW(window, GWL_EXSTYLE) | WS_EX_LAYERED as isize;
                SetWindowLongPtrW(window, GWL_EXSTYLE, extra);
                SetLayeredWindowAttributes(window, 0, alpha, LWA_ALPHA);
            }
            solid.push(is_solid(window));
        }
        hide(&[]);
        unsafe { DestroyWindow(window) };
        assert!(
            plain.pixels().any(|p| p.0 != [0, 0, 0, 255]),
            "nothing shown"
        );
        assert!(hidden.pixels().all(|p| p.0 == [0, 0, 0, 255]));
        assert!(private);
        assert_eq!(solid, [true, true, false]);
    }
}
