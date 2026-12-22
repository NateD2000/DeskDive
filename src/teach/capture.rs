//! The Windows side of Teach: the hooks, the badge, and a worker that asks
//! Windows what each click and key went to. The hooks only queue events,
//! because Windows drops hooks that are slow.
// shortcut: dead keys and input method editors are not composed, so accented
// text typed that way comes out incomplete; read the field's value if needed.
use std::{
    cell::{Cell, OnceCell},
    fs, io,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::mpsc,
    time::{Duration, Instant},
};

use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::GetDpiForSystem, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

use super::{Event, Place, Recorder, Typed};
use crate::{
    config::looks_secret,
    desktop::win32::{
        self, PILL_PROPERTY,
        gdi::{Dib, PhysicalPixels},
    },
    telemetry::timeline,
    uia::{Reader, clean},
};

const CLASS: PCWSTR = w!("DeskDive.Teach");
const LABEL: PCWSTR = w!("Teaching: hold Esc to stop");
const IDLE: Duration = Duration::from_secs(10 * 60);
const HOLD: Duration = Duration::from_secs(1);
/// After this long the focus may have moved on from where the key went.
const LATE: Duration = Duration::from_millis(200);

enum What {
    Down(&'static str, i32, i32),
    Up(&'static str, i32, i32),
    Wheel(i32, i32, i32),
    Key {
        vk: u16,
        scan: u32,
        /// Ctrl, Alt, Shift, Win.
        mods: [bool; 4],
        caps: bool,
    },
}

struct Raw {
    at: Instant,
    window: usize,
    what: What,
}

struct State {
    tx: mpsc::Sender<Raw>,
    badge: HWND,
    started: Instant,
    limit: Duration,
    last: Cell<Instant>,
    escape: Cell<Option<Instant>>,
    caps: Cell<bool>,
    caps_down: Cell<bool>,
}

// The hooks and the badge all run on the thread that made them.
thread_local! {
    static STATE: OnceCell<State> = const { OnceCell::new() };
}

fn own_window(window: HWND) -> bool {
    unsafe { !GetPropW(window, PILL_PROPERTY).is_null() }
}

impl State {
    fn send(&self, window: HWND, what: What) {
        let at = Instant::now();
        self.last.set(at);
        let _ = self.tx.send(Raw {
            at,
            window: window as usize,
            what,
        });
    }

    fn on_mouse(&self, message: u32, event: &MSLLHOOKSTRUCT) {
        if win32::is_own_marker(event.dwExtraInfo) {
            return;
        }
        let (x, y) = (event.pt.x, event.pt.y);
        let what = match message {
            WM_LBUTTONDOWN => What::Down("left", x, y),
            WM_RBUTTONDOWN => What::Down("right", x, y),
            WM_MBUTTONDOWN => What::Down("middle", x, y),
            WM_LBUTTONUP => What::Up("left", x, y),
            WM_RBUTTONUP => What::Up("right", x, y),
            WM_MBUTTONUP => What::Up("middle", x, y),
            WM_MOUSEWHEEL => What::Wheel(i32::from((event.mouseData >> 16) as i16), x, y),
            _ => return,
        };
        // Windows may call the hook with scaled coordinates.
        let window = PhysicalPixels::enter()
            .map(|_pixels| unsafe { GetAncestor(WindowFromPoint(event.pt), GA_ROOT) })
            .unwrap_or(null_mut());
        if !own_window(window) {
            self.send(window, what);
        }
    }

    fn on_key(&self, event: &KBDLLHOOKSTRUCT) {
        if win32::is_own_marker(event.dwExtraInfo) {
            return;
        }
        let vk = event.vkCode as u16;
        let pressed = event.flags & LLKHF_UP == 0;
        if vk == VK_CAPITAL {
            if pressed && !self.caps_down.get() {
                self.caps.set(!self.caps.get());
            }
            self.caps_down.set(pressed);
            return;
        }
        if vk == VK_ESCAPE {
            if pressed {
                let since = self.escape.get().unwrap_or_else(Instant::now);
                self.escape.set(Some(since));
                if since.elapsed() >= HOLD {
                    unsafe { PostMessageW(self.badge, WM_CLOSE, 0, 0) };
                }
                return;
            }
            // A tap counts as a key once it turned out not to be a hold.
            if self.escape.take().is_none_or(|at| at.elapsed() >= HOLD) {
                return;
            }
        } else if !pressed || modifier(vk) {
            return;
        }
        let window = unsafe { GetForegroundWindow() };
        if own_window(window) {
            return;
        }
        let held = |vk: u16| unsafe { GetAsyncKeyState(vk.into()) < 0 };
        let what = What::Key {
            vk,
            scan: event.scanCode,
            mods: [
                held(VK_CONTROL),
                held(VK_MENU),
                held(VK_SHIFT),
                held(VK_LWIN) || held(VK_RWIN),
            ],
            caps: self.caps.get(),
        };
        self.send(window, what);
    }
}

fn modifier(vk: u16) -> bool {
    matches!(
        vk,
        VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    )
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        STATE.with(|state| {
            if let Some(state) = state.get() {
                state.on_mouse(wp as u32, unsafe { &*(lp as *const MSLLHOOKSTRUCT) });
            }
        });
    }
    unsafe { CallNextHookEx(null_mut(), code, wp, lp) }
}

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        STATE.with(|state| {
            if let Some(state) = state.get() {
                state.on_key(unsafe { &*(lp as *const KBDLLHOOKSTRUCT) });
            }
        });
    }
    unsafe { CallNextHookEx(null_mut(), code, wp, lp) }
}

unsafe extern "system" fn badge_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_LBUTTONUP | WM_CLOSE => {
                DestroyWindow(hwnd);
            }
            WM_TIMER => {
                let over = STATE.with(|state| {
                    state.get().is_some_and(|s| {
                        s.started.elapsed() >= s.limit || s.last.get().elapsed() >= IDLE
                    })
                });
                if over {
                    DestroyWindow(hwnd);
                }
            }
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut area = RECT::default();
                GetClientRect(hwnd, &mut area);
                let size = -(area.bottom / 2);
                let font = CreateFontW(size, 0, 0, 0, 600, 0, 0, 0, 0, 0, 0, 0, 0, w!("Inter"));
                let old = SelectObject(dc, font);
                SetBkMode(dc, TRANSPARENT as _);
                SetTextColor(dc, 0x0008_0808);
                let layout = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
                DrawTextW(dc, LABEL, -1, &mut area, layout);
                SelectObject(dc, old);
                DeleteObject(font);
                EndPaint(hwnd, &paint);
            }
            WM_DESTROY => {
                RemovePropW(hwnd, PILL_PROPERTY);
                PostQuitMessage(0);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    0
}

/// Red, on top of everything, just above the taskbar.
fn show_badge() -> io::Result<HWND> {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(badge_proc),
            hInstance: GetModuleHandleW(null()),
            hCursor: LoadCursorW(null_mut(), IDC_HAND),
            hbrBackground: CreateSolidBrush(0x0062_62F8),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let mut work = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
        let px = |v: i32| v * GetDpiForSystem() as i32 / 96;
        let (width, height) = (px(250), px(32));
        let badge = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            LABEL,
            WS_POPUP,
            (work.left + work.right - width) / 2,
            work.bottom - height - px(12),
            width,
            height,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        // Without a badge there is no recording.
        if badge.is_null() || SetPropW(badge, PILL_PROPERTY, badge) == 0 {
            return Err(io::Error::last_os_error());
        }
        ShowWindow(badge, SW_SHOWNOACTIVATE);
        SetTimer(badge, 1, 1000, None);
        Ok(badge)
    }
}

struct Hook(HHOOK);

impl Hook {
    fn install(id: WINDOWS_HOOK_ID, callback: HOOKPROC) -> io::Result<Self> {
        let hook = unsafe { SetWindowsHookExW(id, callback, GetModuleHandleW(null()), 0) };
        if hook.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(hook))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe { UnhookWindowsHookEx(self.0) };
    }
}

pub(super) fn recording() -> bool {
    !unsafe { FindWindowW(CLASS, null()) }.is_null()
}

/// Whether this opens DeskDive's bar, by hotkey or the Copilot key (F23). That
/// is how the person ends a recording, not part of the task.
fn opens_bar(vk: u16, [ctrl, alt, shift, win]: [bool; 4], hotkey: Option<(u32, u32)>) -> bool {
    let held = [
        (ctrl, MOD_CONTROL),
        (alt, MOD_ALT),
        (shift, MOD_SHIFT),
        (win, MOD_WIN),
    ];
    let mods = held
        .iter()
        .filter(|(held, _)| *held)
        .fold(0, |all, (_, one)| all | one);
    vk == VK_F23 || hotkey == Some((mods, vk.into()))
}

/// Asks a running recording to finish.
pub(super) fn stop() -> bool {
    unsafe {
        let badge = FindWindowW(CLASS, null());
        !badge.is_null() && PostMessageW(badge, WM_CLOSE, 0, 0) != 0
    }
}

/// Records until the badge closes. Returns how many lines were written.
pub(super) fn record(
    recorder: Recorder<fs::File>,
    dir: PathBuf,
    limit: Duration,
) -> io::Result<u32> {
    let failed = |_| io::Error::other("Recording stopped unexpectedly");
    let started = Instant::now();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || work(rx, recorder, dir, started));
    // Its own thread: when it ends, so does the sender in STATE, and with it
    // the worker.
    std::thread::spawn(move || watch(tx, started, limit))
        .join()
        .map_err(failed)??;
    worker.join().map_err(failed)?
}

fn watch(tx: mpsc::Sender<Raw>, started: Instant, limit: Duration) -> io::Result<()> {
    let _pixels = PhysicalPixels::enter()?;
    let badge = show_badge()?;
    STATE.with(|state| {
        let _ = state.set(State {
            tx,
            badge,
            started,
            limit,
            last: Cell::new(started),
            escape: Cell::default(),
            caps: Cell::new(unsafe { GetKeyState(VK_CAPITAL.into()) } & 1 != 0),
            caps_down: Cell::default(),
        });
    });
    let _mouse = Hook::install(WH_MOUSE_LL, Some(mouse_hook))?;
    let _keys = Hook::install(WH_KEYBOARD_LL, Some(key_hook))?;
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        unsafe { DispatchMessageW(&msg) };
    }
    Ok(())
}

fn work(
    rx: mpsc::Receiver<Raw>,
    mut recorder: Recorder<fs::File>,
    dir: PathBuf,
    started: Instant,
) -> io::Result<u32> {
    // If this fails, take the badge down too: it must not outlive recording.
    let result = follow(rx, &mut recorder, &dir, started);
    if result.is_err() {
        stop();
    }
    result.map(|()| recorder.events)
}

fn follow(
    rx: mpsc::Receiver<Raw>,
    recorder: &mut Recorder<fs::File>,
    dir: &std::path::Path,
    started: Instant,
) -> io::Result<()> {
    let pixels = PhysicalPixels::enter()?;
    let reader = Reader::new().ok_or_else(|| io::Error::other("UI Automation unavailable"))?;
    let mut frames = 0;
    let mut saving = Vec::new();
    for raw in rx {
        let ms = raw.at.duration_since(started).as_millis() as u64;
        let window = raw.window as HWND;
        if win32::privacy::is_private(window) {
            continue;
        }
        match raw.what {
            What::Down(button, x, y) => {
                let field = reader.at(x, y);
                frames += 1;
                let frame = format!("{frames}.jpg");
                if let Ok(image) = pixels.workspace().and_then(Dib::capture) {
                    let path = dir.join(&frame);
                    // Off this thread, so the next key is not looked up late.
                    saving.push(std::thread::spawn(move || {
                        timeline::write_jpeg(&image, &path)
                    }));
                }
                recorder.event(&Event::Down {
                    ms,
                    button: button.into(),
                    at: [x, y],
                    place: place(window),
                    field,
                    frame,
                })?;
            }
            What::Up(button, x, y) => recorder.event(&Event::Up {
                ms,
                button: button.into(),
                at: [x, y],
            })?,
            What::Wheel(delta, x, y) => recorder.event(&Event::Scroll {
                ms,
                delta,
                at: [x, y],
            })?,
            What::Key {
                vk,
                scan,
                mods,
                caps,
            } => {
                if opens_bar(vk, mods, crate::overlay::pill_hotkey()) {
                    continue;
                }
                let typed = Typed {
                    ms,
                    field: reader.focused(),
                    place: place(window),
                    late: raw.at.elapsed() > LATE,
                };
                if let Some(c) = character(vk, scan, mods, caps, window) {
                    recorder.character(c, typed)?;
                } else if let Some((name, text_key)) = key_name(vk) {
                    let held = ["Ctrl", "Alt", "Shift", "Win"].into_iter().zip(mods);
                    let mut keys: Vec<String> = held
                        .filter(|(_, held)| *held)
                        .map(|(name, _)| name.into())
                        .collect();
                    keys.push(name);
                    recorder.key(keys, text_key, typed)?;
                }
            }
        }
    }
    recorder.flush()?;
    for thread in saving {
        if !matches!(thread.join(), Ok(Ok(()))) {
            tracing::warn!("Failed to save a Teach frame");
        }
    }
    Ok(())
}

/// The window in front now.
pub(super) fn front() -> Place {
    place(unsafe { GetForegroundWindow() })
}

fn place(window: HWND) -> Place {
    let mut title = [0u16; 256];
    let len = unsafe { GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32) };
    let title = String::from_utf16_lossy(&title[..len.max(0) as usize]);
    Place {
        app: win32::process_of(&format!("{window:p}")),
        window: clean(&title).filter(|title| !looks_secret(title)),
        area: unsafe { win32::visible_window_rect(window) }.map(|r| {
            [
                r.left.into(),
                r.top.into(),
                (r.right - r.left).into(),
                (r.bottom - r.top).into(),
            ]
        }),
    }
}

/// The text a key produces, or None for shortcuts and keys such as Tab.
fn character(vk: u16, scan: u32, mods: [bool; 4], caps: bool, window: HWND) -> Option<char> {
    let [ctrl, alt, shift, win] = mods;
    // Dictation and other tools send text this way.
    if vk == VK_PACKET {
        return char::from_u32(scan).filter(|c| !c.is_control());
    }
    // Ctrl and Alt together are AltGr, which types.
    if win || ctrl != alt {
        return None;
    }
    let mut keys = [0u8; 256];
    for (vk, held) in [(VK_CONTROL, ctrl), (VK_MENU, alt), (VK_SHIFT, shift)] {
        keys[vk as usize] = if held { 0x80 } else { 0 };
    }
    keys[VK_CAPITAL as usize] = u8::from(caps);
    let mut out = [0u16; 4];
    // 4 leaves the keyboard state of the app being typed in alone.
    let written = unsafe {
        let layout = GetKeyboardLayout(GetWindowThreadProcessId(window, null_mut()));
        ToUnicodeEx(
            vk.into(),
            scan,
            keys.as_ptr(),
            out.as_mut_ptr(),
            4,
            4,
            layout,
        )
    };
    (written == 1)
        .then(|| char::from_u32(out[0].into()))
        .flatten()
        .filter(|c| !c.is_control())
}

/// A name replay understands, and whether the key can also type text.
fn key_name(vk: u16) -> Option<(String, bool)> {
    let name = match vk {
        VK_ESCAPE => "Escape",
        VK_RETURN => "Enter",
        VK_TAB => "Tab",
        VK_BACK => "Backspace",
        VK_HOME => "Home",
        VK_END => "End",
        VK_INSERT => "Insert",
        VK_DELETE => "Delete",
        VK_LEFT => "Left",
        VK_RIGHT => "Right",
        VK_UP => "Up",
        VK_DOWN => "Down",
        VK_PRIOR => "PageUp",
        VK_NEXT => "PageDown",
        VK_F1..=VK_F24 => return Some((format!("F{}", vk - VK_F1 + 1), false)),
        _ => {
            let c = unsafe { MapVirtualKeyW(vk.into(), MAPVK_VK_TO_CHAR) } & 0xffff;
            let c = char::from_u32(c).filter(|c| !c.is_control())?;
            let name = if c == ' ' { "Space".into() } else { c.into() };
            return Some((name, true));
        }
    };
    Some((name.into(), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_the_bar_is_not_part_of_the_task() {
        let hotkey = Some((MOD_CONTROL | MOD_ALT, u32::from(b'K')));
        let k = u16::from(b'K');
        assert!(opens_bar(k, [true, true, false, false], hotkey));
        assert!(!opens_bar(k, [true, false, false, false], hotkey));
        assert!(!opens_bar(k, [true, true, false, false], None));
        assert!(opens_bar(VK_F23, [false, false, true, true], None));
    }

    #[test]
    fn keys_become_text_or_names() {
        let none = [false; 4];
        let shift = [false, false, true, false];
        let ctrl = [true, false, false, false];
        let window = null_mut();
        let a = u16::from(b'A');
        assert_eq!(character(a, 0, none, false, window), Some('a'));
        assert_eq!(character(a, 0, shift, false, window), Some('A'));
        assert_eq!(character(a, 0, none, true, window), Some('A'));
        assert_eq!(character(a, 0, ctrl, false, window), None);
        assert_eq!(character(VK_TAB, 0, none, false, window), None);
        assert_eq!(character(VK_PACKET, 0xE9, none, false, window), Some('é'));
        assert_eq!(key_name(a), Some(("A".into(), true)));
        assert_eq!(key_name(VK_F5), Some(("F5".into(), false)));
        assert_eq!(key_name(VK_TAB), Some(("Tab".into(), false)));
        assert_eq!(key_name(VK_LSHIFT), None);
    }
}
