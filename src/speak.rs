//! Fork addition: speaks finished text replies with the built-in Windows voice.
// shortcut: one hidden powershell.exe per reply, enabled by DESKDIVE_SPEAK=1 and
// only for local `run` sessions; move to SAPI COM and a [ui] setting if latency,
// overlapping replies or daemon-attached sessions matter.
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use deskdive::control::SessionEvent;
use tokio::sync::broadcast::{Receiver, error::RecvError};

// The reply arrives on stdin, never on the command line, so model text cannot
// inject PowerShell.
const SCRIPT: &str = "[Console]::InputEncoding=[Text.Encoding]::UTF8; \
    Add-Type -AssemblyName System.Speech; \
    (New-Object System.Speech.Synthesis.SpeechSynthesizer).Speak([Console]::In.ReadToEnd())";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn enabled() -> bool {
    std::env::var("DESKDIVE_SPEAK").is_ok_and(|v| v == "1")
}

pub fn spawn(mut events: Receiver<SessionEvent>) {
    tokio::spawn(async move {
        let mut reply = String::new();
        loop {
            match events.recv().await {
                Ok(SessionEvent::Text(delta)) => reply.push_str(&delta),
                // Any state change or error ends the streamed reply.
                Ok(_) => say(&std::mem::take(&mut reply)),
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });
}

fn say(text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let child = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    if let Ok(mut child) = child
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(text.as_bytes());
    }
}
