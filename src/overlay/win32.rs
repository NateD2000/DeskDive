//! All three layered windows and the message pump live on the HUD thread.

use std::{
    cell::RefCell,
    io,
    ptr::{null, null_mut},
    sync::{Arc, Mutex},
    time::Duration,
};
use tiny_skia::Pixmap;
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, SIZE,
            SetLastError, WAIT_FAILED, WPARAM,
        },
        Graphics::{
            Dwm::DwmFlush,
            Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, ClientToScreen, ScreenToClient},
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{
                GetCapture, GetFocus, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE,
                TRACKMOUSEEVENT, TrackMouseEvent,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use super::native::{Surfaces, UiInput};
use super::*;
use crate::desktop::win32::{
    PILL_PROPERTY, exclude_from_capture,
    gdi::{Dib, PhysicalPixels},
    is_own_input, take_overlay_press,
};

const CLASS: PCWSTR = w!("DeskDive.Layer");

fn backend(error: io::Error) -> OverlayError {
    OverlayError::Backend(error.to_string())
}

#[derive(Default)]
struct Pending {
    inputs: Vec<UiInput>,
    pill: HWND,
    panel: HWND,
    region: Option<InputShape>,
    panel_region: Option<InputShape>,
    face: Option<FaceKind>,
    tracking: HWND,
    high_surrogate: Option<u16>,
    voice: Option<Voice>,
}

impl Pending {
    fn character(&mut self, unit: u16) {
        if (0xd800..=0xdbff).contains(&unit) {
            self.high_surrogate = Some(unit);
            return;
        }
        let character = char::decode_utf16(self.high_surrogate.take().into_iter().chain([unit]))
            .find_map(Result::ok);
        match character {
            Some('\r') => self.inputs.push(UiInput::Enter),
            Some('\u{8}') => self.inputs.push(UiInput::Backspace),
            Some('\u{1b}') => self.inputs.push(UiInput::Escape),
            Some(ch) if !ch.is_control() => self.inputs.push(UiInput::Text(ch.into())),
            _ => {}
        }
    }
}

// The window procedure also receives synchronous messages (e.g. IME output)
// outside DispatchMessageW. Buffer them without retaining a pointer to Windows.
thread_local! {
    static PENDING: RefCell<Pending> = RefCell::default();
}

// WinUser.h defines this message alongside TrackMouseEvent. windows-sys
// exports the name only under the separate Controls feature.
const WM_MOUSELEAVE: u32 = 0x02a3;
const WAKE: u32 = WM_APP + 1;
const COPILOT_UP: u32 = WM_APP + 2;

fn emit(input: UiInput) {
    PENDING.with_borrow_mut(|s| s.inputs.push(input));
}

/// Fork: the clipboard's Unicode text, if any, capped at 4,000 characters.
fn clipboard_text(owner: HWND) -> Option<String> {
    use windows_sys::Win32::System::{
        DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
    };
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(owner) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let mut text = None;
        if !handle.is_null() {
            let data = GlobalLock(handle) as *const u16;
            if !data.is_null() {
                let units = GlobalSize(handle) / 2;
                let slice = std::slice::from_raw_parts(data, units);
                let end = slice.iter().position(|&u| u == 0).unwrap_or(units);
                text = Some(
                    String::from_utf16_lossy(&slice[..end])
                        .chars()
                        .take(4000)
                        .collect(),
                );
                GlobalUnlock(handle);
            }
        }
        CloseClipboard();
        text.filter(|t: &String| !t.trim().is_empty())
    }
}
/// Fork: a hotkey (Ctrl+Alt+K, or DESKDIVE_HOTKEY such as "Ctrl+Shift+D";
/// "0" turns it off) opens the pill for a command, and text a dictation tool
/// leaves on the clipboard while the pill is open is typed in. Failures
/// (hotkey taken) leave the pill as it was.
fn listen_for_dictation(pill: HWND) {
    use windows_sys::Win32::{
        System::DataExchange::AddClipboardFormatListener,
        UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey},
    };
    unsafe {
        if let Some((mods, key)) = pill_hotkey() {
            RegisterHotKey(pill, 1, mods | MOD_NOREPEAT, key);
        }
        AddClipboardFormatListener(pill);
        if std::env::var_os(OPEN_ON_START).is_some() {
            SetTimer(pill, OPEN_TICK, 500, None);
        }
    }
    copilot_key(pill);
}

/// Set for a DeskDive the closed-app listener starts, so its pill opens.
const OPEN_ON_START: &str = "DESKDIVE_OPEN_ON_START";
const OPEN_TICK: usize = 9;

/// Asks for the pill until it has focus, because the session behind it may
/// still be starting. Gives up after 10 seconds.
fn open_on_start(hwnd: HWND) {
    static TRIES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let focused = unsafe { GetFocus() } == hwnd;
    if focused || TRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 20 {
        unsafe { KillTimer(hwnd, OPEN_TICK) };
        if focused {
            start_voice(hwnd);
        }
        return;
    }
    emit(UiInput::Hotkey);
}

/// Fork: `deskdive copilot-key`. Waits for the Copilot key while DeskDive is
/// closed and starts it. It sees no other key: everything else passes through.
pub fn run_copilot_listener() -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, SetWindowsHookExW, WH_KEYBOARD_LL,
    };
    // Safety: changing the environment is always thread-safe on Windows.
    unsafe { std::env::set_var(OPEN_ON_START, "1") };
    unsafe {
        if SetWindowsHookExW(WH_KEYBOARD_LL, Some(closed_hook), null_mut(), 0).is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == COPILOT_UP {
                start_deskdive();
            }
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn closed_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::{
            Input::KeyboardAndMouse::VK_F23,
            WindowsAndMessaging::{
                CallNextHookEx, FindWindowW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, PostThreadMessageW,
            },
        },
    };
    let key = unsafe { &*(lp as *const KBDLLHOOKSTRUCT) };
    if code >= 0
        && key.vkCode == u32::from(VK_F23)
        && key.flags & LLKHF_INJECTED == 0
        // An open DeskDive takes the key itself.
        && unsafe { FindWindowW(CLASS, null()) }.is_null()
    {
        if wp == WM_KEYDOWN as WPARAM || wp == WM_SYSKEYDOWN as WPARAM {
            mask_win_key();
        } else {
            // On release, so a held key starts it once.
            unsafe { PostThreadMessageW(GetCurrentThreadId(), COPILOT_UP, 0, 0) };
        }
        return 1;
    }
    unsafe { CallNextHookEx(null_mut(), code, wp, lp) }
}

/// Starts this program again in a console of its own.
pub(crate) fn launch_self(args: &str, hidden: bool) -> bool {
    launch(args, if hidden { SW_HIDE } else { SW_SHOWNORMAL })
}

fn launch(args: &str, show: i32) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let wide = |s: &std::ffi::OsStr| -> Vec<u16> {
        std::os::windows::ffi::OsStrExt::encode_wide(s)
            .chain([0])
            .collect()
    };
    let dir = exe.parent().map(|d| wide(d.as_os_str())).unwrap_or(vec![0]);
    let exe = wide(exe.as_os_str());
    let args = wide(args.as_ref());
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            null(),
            exe.as_ptr(),
            args.as_ptr(),
            dir.as_ptr(),
            show,
        )
    };
    // Up to 32 is an error code.
    result as isize > 32
}

/// The same as the Start menu shortcut: `deskdive run`, console minimized.
fn start_deskdive() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    // Its window takes a moment to appear; don't start a second one.
    if last.is_some_and(|at| at.elapsed() < Duration::from_secs(10)) {
        return;
    }
    *last = Some(Instant::now());
    launch("run", SW_SHOWMINNOACTIVE);
}
static PILL: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Fork: the Copilot key (it sends Win+Shift+F23) opens the pill and starts
/// voice typing, the same as the hotkey. A low-level hook takes F23 before the
/// shell's Copilot shortcut sees it. DESKDIVE_COPILOT_KEY=0 leaves the key alone.
fn copilot_key(pill: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowsHookExW, WH_KEYBOARD_LL};
    if std::env::var("DESKDIVE_COPILOT_KEY").as_deref() == Ok("0") {
        return;
    }
    PILL.store(pill as isize, std::sync::atomic::Ordering::Relaxed);
    // The hook runs on this (HUD) thread's message pump.
    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(copilot_hook), null_mut(), 0) };
}

unsafe extern "system" fn copilot_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::VK_F23,
        WindowsAndMessaging::{CallNextHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, PostMessageW},
    };
    let key = unsafe { &*(lp as *const KBDLLHOOKSTRUCT) };
    if code >= 0 && key.vkCode == u32::from(VK_F23) && key.flags & LLKHF_INJECTED == 0 {
        static DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let down = wp == WM_KEYDOWN as WPARAM || wp == WM_SYSKEYDOWN as WPARAM;
        // Holding the key repeats it; only the first press counts.
        if DOWN.swap(down, std::sync::atomic::Ordering::Relaxed) != down {
            let pill = PILL.load(std::sync::atomic::Ordering::Relaxed) as HWND;
            if down {
                // Without another key between Win down and up, Start would open.
                mask_win_key();
                unsafe { PostMessageW(pill, WM_HOTKEY, 1, 0) };
            } else {
                unsafe { PostMessageW(pill, COPILOT_UP, 0, 0) };
            }
        }
        return 1;
    }
    unsafe { CallNextHookEx(null_mut(), code, wp, lp) }
}

fn mask_win_key() {
    send_keys(&[(0xE8, false), (0xE8, true)]);
}

/// The keys that open the pill, if any.
pub(crate) fn pill_hotkey() -> Option<(u32, u32)> {
    hotkey(&std::env::var("DESKDIVE_HOTKEY").unwrap_or_else(|_| "Ctrl+Alt+K".into()))
}

/// "Ctrl+Alt+K" to RegisterHotKey modifiers and virtual key. Letters, digits
/// and Space only; anything else (including "0") means no hotkey.
fn hotkey(spec: &str) -> Option<(u32, u32)> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
    };
    let mut parts: Vec<String> = spec
        .split('+')
        .map(|p| p.trim().to_ascii_lowercase())
        .collect();
    let key = parts.pop()?;
    let key = match key.as_str() {
        "space" => 0x20,
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => {
            u32::from(k.as_bytes()[0].to_ascii_uppercase())
        }
        _ => return None,
    };
    let mut mods = 0;
    for p in parts {
        mods |= match p.as_str() {
            "ctrl" | "control" => MOD_CONTROL,
            "alt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            "win" => MOD_WIN,
            _ => return None,
        };
    }
    (mods != 0).then_some((mods, key))
}

#[cfg(test)]
#[test]
fn hotkey_specs_parse() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};
    assert_eq!(
        hotkey("Ctrl+Alt+K"),
        Some((MOD_CONTROL | MOD_ALT, u32::from(b'K')))
    );
    assert_eq!(
        hotkey("shift + ctrl + space"),
        Some((MOD_SHIFT | MOD_CONTROL, 0x20))
    );
    assert_eq!(hotkey("0"), None);
    assert_eq!(hotkey("K"), None);
    assert_eq!(hotkey("Ctrl+Hyper+K"), None);
}

const VOICE_START: usize = 7;
const VOICE_TICK: usize = 8;

/// Fork: one hotkey voice session.
struct Voice {
    began: Instant,
    /// Right Shift is held down for Claude's Quick Write.
    holding: bool,
    /// When the text last changed.
    last: Option<Instant>,
    /// Text a dictation tool left on the clipboard without pasting it.
    clip: Option<String>,
    quick: bool,
}

#[derive(Debug, PartialEq)]
enum VoiceStep {
    Wait,
    Release,
    Send,
    Drop,
}

impl Voice {
    fn step(&self, now: Instant, focused: bool) -> VoiceStep {
        let quiet = Duration::from_secs(if self.quick { 1 } else { 2 });
        let expired = now - self.began >= Duration::from_secs(60);
        if self.holding {
            // Finished text means the tool stopped listening, whoever held the key.
            let done = self.last.is_some_and(|t| now - t >= Duration::from_secs(3));
            return if expired || done || !focused {
                VoiceStep::Release
            } else {
                VoiceStep::Wait
            };
        }
        if focused && self.last.is_some_and(|t| now - t >= quiet) {
            VoiceStep::Send
        } else if expired || !focused {
            VoiceStep::Drop
        } else {
            VoiceStep::Wait
        }
    }
}

/// Fork: after the hotkey opens the pill, dictate into it and send the command
/// once the words stop. Claude's Quick Write listens while Right Shift is held,
/// so DeskDive holds it: until the Copilot key is let go, or after a tap until
/// the next tap. DESKDIVE_VOICE_TYPING=windows uses Windows voice typing
/// (Win+H) instead, and 0 leaves the pill open for typing.
// shortcut: "done" is a pause in new text, and Right Shift is Quick Write's
// default key; add a setting if either stops matching. If DeskDive is killed
// mid-hold, tapping Right Shift once frees it.
fn start_voice(hwnd: HWND) {
    if std::env::var("DESKDIVE_VOICE_TYPING").as_deref() == Ok("0") {
        return;
    }
    // The pill takes focus once the editor is shown; give that a moment.
    unsafe { SetTimer(hwnd, VOICE_START, 400, None) };
}

fn voice_timer(hwnd: HWND, id: usize) {
    let now = Instant::now();
    let focused = unsafe { GetFocus() } == hwnd;
    if id == VOICE_START {
        unsafe { KillTimer(hwnd, VOICE_START) };
        if focused {
            let quick = std::env::var("DESKDIVE_VOICE_TYPING").as_deref() != Ok("windows");
            PENDING.with_borrow_mut(|s| {
                s.voice = Some(Voice {
                    began: now,
                    holding: quick,
                    last: None,
                    clip: None,
                    quick,
                })
            });
            if quick {
                press_quick_write();
            } else {
                press_win_h();
            }
            unsafe { SetTimer(hwnd, VOICE_TICK, 250, None) };
        }
        return;
    }
    let step = PENDING.with_borrow(|s| s.voice.as_ref().map(|v| v.step(now, focused)));
    match step {
        Some(VoiceStep::Wait) => {}
        Some(VoiceStep::Release) => {
            release_quick_write();
        }
        Some(VoiceStep::Send | VoiceStep::Drop) | None => {
            unsafe { KillTimer(hwnd, VOICE_TICK) };
            let voice = PENDING.with_borrow_mut(|s| s.voice.take());
            if step == Some(VoiceStep::Send) {
                if let Some(text) = voice.and_then(|v| v.clip) {
                    emit(UiInput::Text(text));
                }
                emit(UiInput::Enter);
            }
        }
    }
}

/// New text reached the pill directly, so a clipboard copy of it is not needed.
fn voice_text() {
    PENDING.with_borrow_mut(|s| {
        if let Some(v) = &mut s.voice {
            v.last = Some(Instant::now());
            v.clip = None;
        }
    });
}

/// During Quick Write, keep the first clipboard text in case no paste follows.
/// Later changes are the tool putting the old clipboard back.
fn voice_clip(text: Option<String>) -> bool {
    PENDING.with_borrow_mut(|s| {
        let Some(v) = s.voice.as_mut().filter(|v| v.quick) else {
            return false;
        };
        if v.last.is_none() && text.is_some() {
            v.last = Some(Instant::now());
            v.clip = text;
        }
        true
    })
}

fn press_quick_write() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LSHIFT, VK_LWIN, VK_RSHIFT};
    // The Copilot key holds Win and Left Shift down too; Quick Write needs
    // Right Shift alone.
    send_keys(&[(VK_LSHIFT, true), (VK_LWIN, true), (VK_RSHIFT, false)]);
}

/// Lets go of Right Shift. False when it was not being held.
fn release_quick_write() -> bool {
    let held = PENDING.with_borrow_mut(|s| {
        s.voice
            .as_mut()
            .is_some_and(|v| std::mem::replace(&mut v.holding, false))
    });
    if held {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RSHIFT;
        send_keys(&[(VK_RSHIFT, true)]);
    }
    held
}

/// A held Copilot key is push-to-talk; a quick tap leaves Quick Write listening
/// until the next tap.
fn copilot_released() {
    let talked = PENDING.with_borrow(|s| {
        s.voice
            .as_ref()
            .is_some_and(|v| v.began.elapsed() >= Duration::from_millis(300))
    });
    if talked {
        release_quick_write();
    }
}

#[cfg(test)]
#[test]
fn voice_sessions_always_let_go_and_send_only_finished_text() {
    let now = Instant::now() + Duration::from_secs(100);
    let ago = |secs| now - Duration::from_secs(secs);
    let voice = |began, holding, last| Voice {
        began: ago(began),
        holding,
        last,
        clip: None,
        quick: true,
    };
    assert_eq!(voice(5, true, None).step(now, true), VoiceStep::Wait);
    assert_eq!(voice(5, true, None).step(now, false), VoiceStep::Release);
    assert_eq!(voice(60, true, None).step(now, true), VoiceStep::Release);
    assert_eq!(
        voice(9, true, Some(ago(3))).step(now, true),
        VoiceStep::Release
    );
    assert_eq!(voice(5, false, None).step(now, true), VoiceStep::Wait);
    assert_eq!(voice(5, false, Some(now)).step(now, true), VoiceStep::Wait);
    assert_eq!(
        voice(5, false, Some(ago(1))).step(now, true),
        VoiceStep::Send
    );
    // Never send into a pill the user has left.
    assert_eq!(
        voice(5, false, Some(ago(1))).step(now, false),
        VoiceStep::Drop
    );
    assert_eq!(voice(60, false, None).step(now, true), VoiceStep::Drop);
}

fn press_win_h() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_LWIN;
    let h = u16::from(b'H');
    send_keys(&[(VK_LWIN, false), (h, false), (h, true), (VK_LWIN, true)]);
}
fn send_keys(keys: &[(u16, bool)]) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
        MapVirtualKeyW, SendInput,
    };
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|&(vk, up)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    // Some listeners tell Right Shift apart by scan code.
                    wScan: unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } as u16,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        })
        .collect();
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
}
fn paste_into(hwnd: HWND, dictated: bool) {
    if let Some(text) = clipboard_text(hwnd) {
        let line = text.replace(['\r', '\n'], " ").trim().to_owned();
        // Dictation sends straight away; DESKDIVE_DICTATION_SEND=0 waits for Enter.
        emit(
            if dictated && std::env::var("DESKDIVE_DICTATION_SEND").as_deref() != Ok("0") {
                UiInput::Dictated(line)
            } else {
                UiInput::Text(line)
            },
        );
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (pill, panel) = PENDING.with_borrow(|s| (s.pill == hwnd, s.panel == hwnd));
    let accepts = |x, y| {
        PENDING.with_borrow(|s| {
            let mask = if panel { s.panel_region } else { s.region };
            (pill || panel) && mask.is_some_and(|shape| shape.contains(x, y))
        })
    };
    let x = i32::from(lp as i16);
    let y = i32::from((lp >> 16) as i16);
    let global = || {
        let mut point = POINT { x, y };
        (unsafe { ClientToScreen(hwnd, &mut point) } != 0).then_some(point)
    };
    match msg {
        WAKE => return 0,
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
        WM_NCHITTEST => {
            let mut point = POINT { x, y };
            let hit = unsafe { ScreenToClient(hwnd, &mut point) } != 0 && accepts(point.x, point.y);
            return if hit {
                HTCLIENT as LRESULT
            } else {
                HTTRANSPARENT as LRESULT
            };
        }
        WM_LBUTTONDOWN if accepts(x, y) && !is_own_input() => {
            if let Some(at) = take_overlay_press(hwnd, x, y) {
                if panel {
                    unsafe { SetCapture(hwnd) };
                    emit(UiInput::PanelClick(x, y));
                } else if let Some(p) = global() {
                    unsafe { SetCapture(hwnd) };
                    emit(UiInput::Click(
                        x,
                        y,
                        crate::desktop::InputSource::Physical,
                        at,
                    ));
                    emit(UiInput::Press(p.x, p.y));
                }
            }
        }
        WM_MOUSEWHEEL if (pill || panel) && !is_own_input() => {
            let rows = -i32::from((wp >> 16) as i16).signum();
            if panel {
                emit(UiInput::PanelScroll(rows));
            } else if PENDING.with_borrow(|s| s.face == Some(FaceKind::Trusted)) {
                emit(UiInput::CardScroll(rows));
            }
        }
        WM_MOUSEMOVE if (pill || panel) && !is_own_input() => {
            if PENDING.with_borrow(|s| s.tracking != hwnd) {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if unsafe { TrackMouseEvent(&mut track) } != 0 {
                    PENDING.with_borrow_mut(|s| s.tracking = hwnd);
                }
            }
            if panel {
                if unsafe { GetCapture() } == hwnd {
                    emit(UiInput::PanelDrag(x, y, false));
                } else {
                    emit(UiInput::PanelHover(accepts(x, y).then_some((x, y))));
                }
            } else if let Some(p) = global() {
                emit(UiInput::Motion(p.x, p.y));
            }
        }
        WM_MOUSELEAVE if pill || panel => {
            PENDING.with_borrow_mut(|s| {
                if s.tracking == hwnd {
                    s.tracking = null_mut();
                }
            });
            if !is_own_input() {
                emit(if panel {
                    UiInput::PanelHover(None)
                } else {
                    UiInput::Leave
                });
            }
        }
        WM_LBUTTONUP if (pill || panel) && !is_own_input() => {
            if panel {
                emit(UiInput::PanelDrag(x, y, true));
            } else if let Some(p) = global() {
                emit(UiInput::Release(p.x, p.y));
            }
            // ReleaseCapture synchronously sends WM_CAPTURECHANGED. Finish
            // the click or snap before that message cancels any pending drag.
            if unsafe { GetCapture() } == hwnd {
                unsafe { ReleaseCapture() };
            }
        }
        WM_CAPTURECHANGED if pill => {
            emit(UiInput::CancelDrag);
        }
        WM_RBUTTONUP if pill && !is_own_input() => emit(UiInput::TogglePanel),
        // Ctrl+V: dictation tools such as Quick Write leave their text on the clipboard.
        WM_CHAR if wp == 0x16 && !is_own_input() && unsafe { GetFocus() } == hwnd => {
            voice_text();
            paste_into(hwnd, false)
        }
        WM_CLIPBOARDUPDATE if pill && unsafe { GetFocus() } == hwnd => {
            let text = clipboard_text(hwnd).map(|t| t.replace(['\r', '\n'], " "));
            if !voice_clip(text) {
                paste_into(hwnd, true)
            }
        }
        WM_HOTKEY if pill => {
            if !release_quick_write() {
                emit(UiInput::Hotkey);
                start_voice(hwnd);
            }
        }
        COPILOT_UP if pill => copilot_released(),
        WM_TIMER if pill && wp == OPEN_TICK => open_on_start(hwnd),
        WM_TIMER if pill && (wp == VOICE_START || wp == VOICE_TICK) => voice_timer(hwnd, wp),
        WM_CHAR if !is_own_input() && unsafe { GetFocus() } == hwnd => {
            voice_text();
            PENDING.with_borrow_mut(|state| state.character(wp as u16));
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
            PENDING.with_borrow_mut(|state| state.inputs.push(UiInput::Redraw));
        }
        WM_CLOSE => PENDING.with_borrow_mut(|state| state.inputs.push(UiInput::Escape)),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    0
}

struct Layer {
    hwnd: HWND,
    dib: Option<Dib>,
    bounds: Option<Rect>,
}

impl Layer {
    fn new(extra: WINDOW_EX_STYLE) -> Result<Self, OverlayError> {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | extra,
                CLASS,
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(OverlayError::Unavailable(
                io::Error::last_os_error().to_string(),
            ));
        }
        Ok(Self {
            hwnd,
            dib: None,
            bounds: None,
        })
    }

    fn passthrough(&self, pass: bool) -> ResultOf<()> {
        unsafe {
            let style = GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32;
            if style == 0 {
                return Err(backend(io::Error::last_os_error()));
            }
            let next = if pass {
                style | WS_EX_TRANSPARENT
            } else {
                style & !WS_EX_TRANSPARENT
            };
            SetLastError(0);
            if SetWindowLongW(self.hwnd, GWL_EXSTYLE, next as i32) == 0 && GetLastError() != 0 {
                return Err(backend(io::Error::last_os_error()));
            }
        }
        Ok(())
    }

    // HTTRANSPARENT alone cannot pass a hit to another process. Preserve
    // premultiplied coverage inside the face and zero all four channels in
    // every clear corner. Shadows live on the pass-through Canvas.
    fn chrome(
        &mut self,
        image: &Pixmap,
        bounds: Rect,
        damage: Option<Rect>,
        input: Option<InputShape>,
    ) -> ResultOf<()> {
        let mut cropped;
        let pixels = if let Some(shape) = input
            && shape.radius_px > 0
        {
            cropped = image.clone();
            let width = cropped.width() as usize;
            let r = shape.radius_px as usize;
            let h = cropped.height() as usize;
            for (y, row) in cropped.pixels_mut().chunks_mut(width).enumerate() {
                if y >= r && y + r < h {
                    continue;
                }
                for x in 0..r.min(width) {
                    if shape.contains(x as i32, y as i32) {
                        break;
                    }
                    row[x] = tiny_skia::PremultipliedColorU8::TRANSPARENT;
                    row[width - 1 - x] = tiny_skia::PremultipliedColorU8::TRANSPARENT;
                }
            }
            &cropped
        } else {
            image
        };
        self.draw(pixels, bounds, damage.as_ref().map(std::slice::from_ref))
    }

    fn draw(
        &mut self,
        image: &Pixmap,
        bounds: Rect,
        damage: Option<&[Rect]>,
    ) -> Result<(), OverlayError> {
        let size = (bounds.width, bounds.height);
        if (image.width(), image.height()) != size {
            return Err(backend(io::Error::other(
                "Surface dimensions do not match bounds",
            )));
        }
        if self.dib.as_ref().is_none_or(|dib| dib.size != size) {
            self.dib = Some(Dib::new(bounds.width, bounds.height).map_err(backend)?);
            self.bounds = None;
        }
        let full = [Rect {
            x: 0,
            y: 0,
            ..bounds
        }];
        let damage = if self.bounds == Some(bounds) {
            damage.unwrap_or(&full)
        } else {
            &full
        };
        let Some((dc, r)) = self
            .dib
            .as_mut()
            .unwrap()
            .upload_rects(image.data(), damage)
            .map_err(backend)?
        else {
            return Ok(());
        };
        let dirty = RECT {
            left: r.x,
            top: r.y,
            right: r.x + r.width as i32,
            bottom: r.y + r.height as i32,
        };
        let location = POINT {
            x: bounds.x,
            y: bounds.y,
        };
        let size = SIZE {
            cx: bounds.width as i32,
            cy: bounds.height as i32,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let origin = POINT::default();
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            pptDst: &location,
            psize: &size,
            hdcSrc: dc,
            pptSrc: &origin,
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: &dirty,
            ..Default::default()
        };
        if unsafe { UpdateLayeredWindowIndirect(self.hwnd, &info) } == 0 {
            self.bounds = None;
            return Err(backend(io::Error::last_os_error()));
        }
        self.bounds = Some(bounds);
        Ok(())
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            RemovePropW(self.hwnd, PILL_PROPERTY);
            DestroyWindow(self.hwnd);
        }
    }
}

pub(super) struct Windows {
    canvas: Layer,
    pill: Layer,
    panel: Layer,
    panel_visible: bool,
    wake: Arc<Mutex<isize>>,
    excluded: bool,
    visible: bool,
    target: Option<HWND>,
    pixels: PhysicalPixels,
}

impl Windows {
    pub(super) fn new() -> Result<Self, OverlayError> {
        let pixels = PhysicalPixels::enter().map_err(backend)?;
        unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: GetModuleHandleW(null()),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: CLASS,
                ..Default::default()
            };
            // One process-local class is shared by all HUD instances.
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(OverlayError::Unavailable(
                    io::Error::last_os_error().to_string(),
                ));
            }
        }
        let canvas = Layer::new(WS_EX_TRANSPARENT)?;
        let pill = Layer::new(WS_EX_TRANSPARENT)?;
        let panel = Layer::new(WS_EX_TRANSPARENT)?;
        for hwnd in [pill.hwnd, panel.hwnd] {
            if unsafe { SetPropW(hwnd, PILL_PROPERTY, hwnd) } == 0 {
                return Err(backend(io::Error::last_os_error()));
            }
        }
        let excluded = exclude_from_capture(canvas.hwnd)
            & exclude_from_capture(pill.hwnd)
            & exclude_from_capture(panel.hwnd);
        PENDING.with_borrow_mut(|s| {
            s.pill = pill.hwnd;
            s.panel = panel.hwnd;
        });
        listen_for_dictation(pill.hwnd);
        Ok(Self {
            wake: Arc::new(Mutex::new(canvas.hwnd as isize)),
            canvas,
            pill,
            panel,
            panel_visible: false,
            excluded,
            visible: false,
            target: None,
            pixels,
        })
    }

    fn focus_editor(&self) -> Result<(), OverlayError> {
        unsafe {
            if GetForegroundWindow() != self.pill.hwnd && SetForegroundWindow(self.pill.hwnd) == 0 {
                return Err(OverlayError::Backend("SetForegroundWindow".into()));
            }
            SetFocus(self.pill.hwnd);
            if GetFocus() != self.pill.hwnd {
                return Err(backend(io::Error::last_os_error()));
            }
        }
        Ok(())
    }
}

impl Surfaces for Windows {
    fn supports_partial_canvas_updates(&self) -> bool {
        true
    }
    fn poll_interval(&self) -> Option<Duration> {
        None
    }
    fn waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let wake = self.wake.clone();
        Some(Arc::new(move || {
            // Serialize with teardown so an old waker cannot post to a reused handle.
            let hwnd = wake.lock().unwrap();
            if *hwnd != 0 {
                unsafe { PostMessageW(*hwnd as HWND, WAKE, 0, 0) };
            }
        }))
    }
    fn wait(&mut self, timeout: Option<Duration>) -> ResultOf<()> {
        // A synchronous window message may already have buffered input.
        if PENDING.with_borrow(|s| !s.inputs.is_empty()) {
            return Ok(());
        }
        let ms = timeout.map_or(u32::MAX, |t| {
            t.as_nanos()
                .div_ceil(1_000_000)
                .min(u128::from(u32::MAX - 1)) as u32
        });
        if unsafe { MsgWaitForMultipleObjectsEx(0, null(), ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }
            == WAIT_FAILED
        {
            return Err(backend(io::Error::last_os_error()));
        }
        Ok(())
    }
    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
        crate::desktop::win32::enumerate_monitors()
            .map_err(|e| OverlayError::Backend(e.to_string()))
    }

    fn draw_update(&mut self, u: DrawUpdate<'_>) -> ResultOf<()> {
        let (pill, panel, face) = PENDING.with_borrow(|s| (s.region, s.panel_region, s.face));
        let pill_changed =
            pill != u.pill_input || face != Some(u.face) || self.pill.bounds != Some(u.pill_bounds);
        let panel_changed = panel != u.panel_input || self.panel.bounds != u.panel.map(|(_, b)| b);
        if pill_changed && pill.is_some() {
            PENDING.with_borrow_mut(|s| s.region = None);
            self.pill.passthrough(true)?;
        }
        if panel_changed && panel.is_some() {
            PENDING.with_borrow_mut(|s| s.panel_region = None);
            self.panel.passthrough(true)?;
        }
        if let Some(image) = u.canvas {
            self.canvas.draw(image, u.workspace, u.damage)?;
        }
        if u.pill_dirty || pill_changed {
            self.pill
                .chrome(u.pill, u.pill_bounds, u.pill_damage, u.pill_input)?;
        }
        match u.panel {
            Some((image, bounds)) if u.panel_dirty || !self.panel_visible || panel_changed => {
                self.panel.chrome(image, bounds, None, u.panel_input)?;
                if self.visible && !self.panel_visible {
                    unsafe { ShowWindow(self.panel.hwnd, SW_SHOWNOACTIVATE) };
                }
                self.panel_visible = true;
            }
            None if self.panel_visible => {
                unsafe {
                    if GetCapture() == self.panel.hwnd {
                        ReleaseCapture();
                    }
                    ShowWindow(self.panel.hwnd, SW_HIDE);
                }
                self.panel_visible = false;
            }
            _ => {}
        }
        if pill_changed && u.pill_input.is_some() {
            self.pill.passthrough(false)?;
        }
        if panel_changed && u.panel_input.is_some() {
            self.panel.passthrough(false)?;
        }
        PENDING.with_borrow_mut(|s| {
            s.region = u.pill_input;
            s.panel_region = u.panel_input;
            s.face = Some(u.face);
        });
        super::hud_snapshot::update(
            u.workspace,
            self.excluded,
            (u.pill_dirty || pill_changed).then_some((u.pill_bounds, u.pill)),
            u.panel.map(|(img, b)| (b, img)),
            u.panel.is_none(),
            u.canvas.map(|img| (u.workspace, img)),
        );
        Ok(())
    }

    fn capture_excluded(&self) -> Result<bool, OverlayError> {
        Ok(self.excluded)
    }

    fn workspace(&self) -> Result<Rect, OverlayError> {
        self.pixels.workspace().map_err(backend)
    }

    fn supports_transient_canvas(&self) -> bool {
        true
    }
    fn pointer_position(&self) -> Result<Option<(i32, i32)>, OverlayError> {
        let point = self.pixels.cursor().map_err(backend)?;
        Ok(Some((point.x, point.y)))
    }

    fn draw(
        &mut self,
        canvas: Option<&Pixmap>,
        pill: &Pixmap,
        workspace: Rect,
        pill_bounds: Rect,
    ) -> Result<(), OverlayError> {
        if let Some(image) = canvas {
            self.canvas.draw(image, workspace, None)?;
        }
        self.pill.draw(pill, pill_bounds, None)
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), OverlayError> {
        if self.visible == visible {
            return Ok(());
        }
        // Restoring after an observation can show the unexcluded HUD without a repaint.
        if visible
            && !self.excluded
            && let Some(workspace) = self.canvas.bounds
            && super::hud_snapshot::overlay_excluded().is_none()
        {
            super::hud_snapshot::update(workspace, self.excluded, None, None, false, None);
        }
        let command = if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };
        unsafe {
            ShowWindow(self.canvas.hwnd, command);
            ShowWindow(self.pill.hwnd, command);
            if self.panel_visible {
                ShowWindow(self.panel.hwnd, command);
            }
        }
        self.visible = visible;
        if !visible {
            super::hud_snapshot::clear();
        }
        if !visible && !self.excluded {
            // Without native exclusion, wait for the compositor before the
            // caller acquires the desktop DC for capture.
            let result = unsafe { DwmFlush() };
            if result < 0 {
                // A failed hide must not strand the HUD off screen.
                let _ = self.set_visible(true);
                return Err(OverlayError::Backend(format!("DwmFlush: {result:#x}")));
            }
        } else if visible && self.target.is_some() {
            self.focus_editor()?;
        }
        Ok(())
    }

    fn set_editing(&mut self, editing: bool) -> Result<(), OverlayError> {
        if editing && self.target.is_none() {
            // The controller has now acknowledged BeginEdit by presenting
            // Editing. Earlier passive clicks never activate this window.
            self.target = Some(unsafe { GetForegroundWindow() });
            if self.visible
                && let Err(error) = self.focus_editor()
            {
                let _ = self.set_editing(false);
                return Err(error);
            }
        } else if !editing && let Some(target) = self.target.take() {
            PENDING.with_borrow_mut(|state| state.high_surrogate = None);
            unsafe {
                // If the user switched apps, honor that choice.
                if GetForegroundWindow() == self.pill.hwnd
                    && IsWindow(target) != 0
                    && SetForegroundWindow(target) == 0
                {
                    return Err(OverlayError::Backend("SetForegroundWindow".into()));
                }
            }
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<Vec<UiInput>, OverlayError> {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return Err(OverlayError::Unavailable("WM_QUIT".into()));
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let mut inputs = PENDING.with_borrow_mut(|state| std::mem::take(&mut state.inputs));
        if self.visible && self.target.is_some() && unsafe { GetFocus() } != self.pill.hwnd {
            self.set_editing(false)?;
            inputs.push(UiInput::FocusLost);
        }
        Ok(inputs)
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        super::hud_snapshot::clear();
        *self.wake.lock().unwrap() = 0;
        let _ = self.set_editing(false);
        PENDING.with_borrow_mut(|s| *s = Pending::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_up_finishes_drag_before_capture_change() {
        let windows = Windows::new().unwrap();
        let hwnd = windows.pill.hwnd;
        unsafe {
            SetCapture(hwnd);
            assert_eq!(GetCapture(), hwnd);
            procedure(hwnd, WM_LBUTTONUP, 0, 0);
            assert!(GetCapture().is_null());
        }
        PENDING.with_borrow(|state| {
            assert!(matches!(
                state.inputs.as_slice(),
                [.., UiInput::Release(..), UiInput::CancelDrag]
            ));
        });
    }

    #[test]
    fn editor_decodes_surrogate_pairs_and_control_characters() {
        let mut state = Pending::default();
        for unit in "字🌊\u{8}\r\u{1b}".encode_utf16() {
            state.character(unit);
        }
        assert!(matches!(state.inputs.as_slice(), [
            UiInput::Text(a), UiInput::Text(b), UiInput::Backspace, UiInput::Enter, UiInput::Escape
        ] if a == "字" && b == "🌊"));
    }
}
