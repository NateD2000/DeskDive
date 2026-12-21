//! Fork addition: speaks finished text replies, with ElevenLabs when
//! ELEVENLABS_API_KEY is set and the built-in Windows voice otherwise.
// shortcut: one hidden powershell.exe per reply, enabled by DESKDIVE_SPEAK=1 and
// only for local `run` sessions; move to SAPI COM / native HTTP and a [ui]
// setting if latency, overlapping replies or daemon-attached sessions matter.
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};

use deskdive::control::{SessionEvent, SessionState};
use tokio::sync::broadcast::{Receiver, error::RecvError};

// The reply arrives on stdin and the key through the inherited environment,
// never on the command line, so model text cannot inject PowerShell and the
// key never shows in process listings. ElevenLabs returns raw 22.05 kHz PCM,
// which gets a WAV header so the built-in SoundPlayer can play it. Any failure
// (no key, network, quota) falls back to the Windows voice. Default voice is
// the library voice "Elise - Warm, Natural and Engaging" at speed 1.2; override
// with DESKDIVE_VOICE_ID and DESKDIVE_VOICE_SPEED (0.7-1.2). Single quotes
// only: double quotes would be mangled by argument escaping.
const SCRIPT: &str = r#"
[Console]::InputEncoding = [Text.Encoding]::UTF8
$t = [Console]::In.ReadToEnd()
try {
  if (-not $env:ELEVENLABS_API_KEY) { throw 'no key' }
  [Net.ServicePointManager]::SecurityProtocol = 'Tls12'
  $v = $env:DESKDIVE_VOICE_ID; if (-not $v) { $v = 'EST9Ui6982FZPSi7gCHi' }
  # ElevenLabs accepts speed 0.7-1.2 on Flash; default to the fastest.
  $sp = 1.2; if ($env:DESKDIVE_VOICE_SPEED) { $sp = [Math]::Min(1.2, [Math]::Max(0.7, [double]$env:DESKDIVE_VOICE_SPEED)) }
  $body = [Text.Encoding]::UTF8.GetBytes((@{ text = $t; model_id = 'eleven_flash_v2_5'; voice_settings = @{ speed = $sp } } | ConvertTo-Json -Compress))
  $req = [Net.WebRequest]::Create('https://api.elevenlabs.io/v1/text-to-speech/' + $v + '?output_format=pcm_22050')
  $req.Method = 'POST'; $req.ContentType = 'application/json'; $req.Timeout = 20000
  $req.Headers.Add('xi-api-key', $env:ELEVENLABS_API_KEY)
  $s = $req.GetRequestStream(); $s.Write($body, 0, $body.Length); $s.Close()
  $pcm = New-Object IO.MemoryStream; $req.GetResponse().GetResponseStream().CopyTo($pcm)
  $n = [int]$pcm.Length; if ($n -eq 0) { throw 'empty audio' }
  $wav = New-Object IO.MemoryStream; $w = New-Object IO.BinaryWriter($wav)
  $w.Write([Text.Encoding]::ASCII.GetBytes('RIFF')); $w.Write([int](36 + $n))
  $w.Write([Text.Encoding]::ASCII.GetBytes('WAVEfmt ')); $w.Write([int]16)
  $w.Write([int16]1); $w.Write([int16]1); $w.Write([int]22050); $w.Write([int]44100)
  $w.Write([int16]2); $w.Write([int16]16)
  $w.Write([Text.Encoding]::ASCII.GetBytes('data')); $w.Write([int]$n); $w.Write($pcm.ToArray())
  $wav.Position = 0
  (New-Object Media.SoundPlayer($wav)).PlaySync()
} catch {
  Add-Type -AssemblyName System.Speech
  (New-Object System.Speech.Synthesis.SpeechSynthesizer).Speak($t)
}
"#;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn enabled() -> bool {
    std::env::var("DESKDIVE_SPEAK").is_ok_and(|v| v == "1")
}

pub fn spawn(mut events: Receiver<SessionEvent>) {
    tokio::spawn(async move {
        let mut reply = String::new();
        let mut speaking: Option<Child> = None;
        loop {
            match events.recv().await {
                Ok(SessionEvent::Text(delta)) => reply.push_str(&delta),
                // Barge-in: opening the pill or speaking a new command cuts Elise off.
                Ok(SessionEvent::State(SessionState::Editing | SessionState::Listening)) => {
                    reply.clear();
                    hush(&mut speaking);
                }
                // Any other state change or error ends the streamed reply.
                Ok(_) => {
                    let text = std::mem::take(&mut reply);
                    if !text.trim().is_empty() {
                        hush(&mut speaking);
                        speaking = say(&text);
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });
}

fn hush(speaking: &mut Option<Child>) {
    if let Some(mut child) = speaking.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn say(text: &str) -> Option<Child> {
    let mut command = Command::new("powershell.exe");
    // Without the key the script never connects and uses the Windows voice.
    if !deskdive::net_allow::allowed("api.elevenlabs.io") {
        command.env_remove("ELEVENLABS_API_KEY");
    }
    let child = command
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let mut child = child.ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(speakable(text).as_bytes());
    }
    Some(child)
}

/// Key combos such as "Ctrl+Alt+K" read as words ("Control Alt K"), not one blob.
fn speakable(text: &str) -> String {
    let mut out = text.to_owned();
    for (from, to) in [
        ("Ctrl+", "Control "),
        ("Alt+", "Alt "),
        ("Shift+", "Shift "),
        ("Win+", "Windows "),
        ("Cmd+", "Command "),
    ] {
        out = out.replace(from, to);
    }
    out
}

#[cfg(test)]
#[test]
fn key_combos_are_spoken_as_words() {
    assert_eq!(speakable("Press Ctrl+Alt+K now"), "Press Control Alt K now");
    assert_eq!(speakable("Win+Shift+F23"), "Windows Shift F23");
}
