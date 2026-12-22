# Configuration Guide (`deskdive.toml` v1)

DeskDive stores configuration in `~/.config/deskdive/deskdive.toml` (or pass `--config <FILE>` on any command). Secrets never belong in `deskdive.toml`.

See the full annotated template in [`deskdive.example.toml`](../deskdive.example.toml).

## Why five roles (and why you only need one model)

DeskDive separates desktop automation into five independent roles under `[routing]`:

| Role | What it does | Built-in default (no model needed) |
| --- | --- | --- |
| `speech` | Turns voice into text or forwards realtime audio | `"disabled"` (or `"passthrough"` for realtime voice+screen models) |
| `brain` | Reads the goal and screenshot, plans the next step | **Required for standalone `deskdive run`** |
| `decide` | Fast yes/no/choice guardrails (addressability, risk checks) | `"local"` (built-in deterministic rules) |
| `motor` | Translates a target into pointer coordinates | `"direct"` (direct coordinates, zero CUDA) |
| `verify` | Checks whether an action changed the expected screen/window state | `"os"` (instant OS predicate checks, zero CUDA) |

You can reuse one provider across multiple roles and override `model` per role, just like the default template in `deskdive.example.toml`:

```toml
version = 1

[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
credential_name = "work"
thinking = false

[routing]
speech = "disabled"
brain = { provider = "shared", model = "deepseek-chat" }
decide = "local"
motor = "direct"
verify = { provider = "shared", model = "deepseek-reasoner" }

[control]
model_timeout_secs = 60
action_block_enabled = false

[ui]
locale = "en"
hud_scale = 1.0
```

## Explicit model IDs (no hidden stale defaults)

Starting in `v0.4.0`, generic and local provider kinds do **not** silently inject hardcoded legacy model IDs. Set `model = "<your-model-id>"` explicitly (either on `[providers.<name>]` or per role inside `[routing]`) for:

- `openai`, `openai-compat`, `openai-compatible`, `openai-responses`
- `anthropic`
- `gemini-http`
- `ollama`
- `openai-transcribe`
- `cerebras`
- `sglang-omni`, `openai-grounding`

If `model` is omitted on these kinds, DeskDive returns a configuration error. Official single-protocol endpoints keep aligned defaults: `deepseek-chat` -> `deepseek-chat`, `gemini-live` -> `gemini-4-live`, and `qwen-omni-realtime` -> `qwen3.8-omni-flash-realtime`.

## Storing API keys privately

Use either standard environment variables (`DEEPSEEK_API_KEY`, `GEMINI_API_KEY`, `DASHSCOPE_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) or DeskDive's owner-only credentials store (`~/.config/deskdive/env`, `chmod 600`):

```sh
# Preferred: reads one secret from stdin (never appears in process argv)
printf '%s\n' "$DEEPSEEK_API_KEY" | deskdive credential set work

# Inspect stored key names (values are never printed)
deskdive credential list
```

Local loopback endpoints (`127.0.0.1`, `localhost`) skip API keys unless you explicitly set `api_key_env` or `credential_name`.

## Execution modes, pacing, and HUD settings

Under `[control]`:
- `execution_mode`:
  - `"standard"` (default) runs routine actions directly and pauses risky actions at the local `Confirm` card.
  - `"step_confirm"` requires local confirmation before each desktop action and each still export.
  - `"dry_run"` plans and reports actions without touching the desktop (`executed = false`).
  - `"guide"` provides guidance without desktop input.
- `pacing`:
  - `"quick"`: minimal pause before clicking.
  - `"standard"` (default): balanced human-readable motion.
  - `"calm"`: adds a `300 ms` pre-click guard; any user pointer movement past the guard threshold (`3 px` observed on 2x macOS M4) cancels the click cleanly.
- `unknown_text_focus`: `"block"` (default) or `"confirm"`. On macOS, `"confirm"` allows a named single-operation approval prompt only when both accessibility queries return `kAXErrorNoValue` (`-25212`) for the same stable foreground application and window. Secure input, secure fields, and query errors always block.
- `interrupt_on_external_input`: `false` by default. When enabled, external injected input may pause or trigger double-Escape, never approve confirmations, send F8 pointing, or restore monitor health.
- `wayland_monitor`: `false` by default. Enables opt-in read-only evdev monitoring for physical interruption tracking on Linux Wayland.
- `wayland_restore_token`: `false` by default. Permits storing only the ScreenCast selection token privately so repeated Wayland captures can reuse the chosen screen. Grants no input or approval rights.

Under `[ui]`:
- `locale`: `"en"`, `"zh-cn"`, `"ja"`, `"ko"`, `"es"`, `"pt-br"`, `"ru"`, `"de"`
- `hud_style`: `"pill"`, `"companion"`, `"tray-only"`
- `hud_anchor`: `"top-left"`, `"top-right"`, `"middle-left"`, `"middle-right"`, `"bottom-left"`, `"bottom-right"`
- `hud_scale`: `0.5` to `3.0`
- `share_annotations`: `false` by default. On Windows, allows only the separate non-interactive passive annotation layer to be shared when display affinity exclusion is effective. Pill, Panel, Canvas, Confirm, review previews, and REC remain excluded.

Under `[screenshots]`:
- Still Export is off by default. Set `dir` to a local directory to let the Brain request `save_screenshot` in `"standard"` or `"step_confirm"`. Each save shows a local notice. In `"step_confirm"`, you must approve each save. At most one original pre-action or reviewed frame can be saved per turn. File paths and image bytes stay out of model feedback and memory.

These preferences can be changed persistently in `deskdive ui` (`4 System`) or by editing `deskdive.toml`, and temporarily overridden per command via `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, and `--skin`. Changing `[control]` opt-ins or `[screenshots]` directories applies to new sessions or after restarting the daemon.

## Optional local recording, watch, EOT, and provider metadata

- `[recording]` (human-initiated only via CLI/TUI/popover; never exposed to AI models or MCP):
  - `output_dir`: target directory for finalized MP4 files (defaults to `~/.config/deskdive/recordings`).
  - `include_hud`: `true` by default; `false` omits DeskDive's HUD when supported by the OS recorder (on Windows without capture exclusion support, returns a clean unsupported error).
  - `max_disk_mb`: optional positive cap; old recordings are never auto-deleted (stops cleanly when full).
- `[watch]` (optional passive local-first monitor; holds zero desktop control authority):
  - `enabled`: `false` by default; `interval_ms` (default `2000`), `allow_remote` (`false`), optional `max_calls`, optional `condition`.
- `[control.speech_eot]` (optional external HTTP end-of-turn sidecar):
  - `enabled`: `false` by default; optional `endpoint`, `timeout_ms`, and `threshold` (`0.0` to `1.0`).
- Per-provider `[providers.<name>]` fields:
  - `timeout_secs`: optional positive integer (`>= 1`).
  - `vision_max_edge`: optional positive pixel limit (`>= 1`); HTTP Brain defaults to `1280` without upscaling.
  - `vision_detail`: optional image detail (`auto`, `low`, `high`, or `original`); Gemini Live maps `low`/`high` to `mediaResolution`, which trades image tokens for detail.
  - `http_headers`: optional map of non-secret public HTTP headers sent on HTTP model and transcription requests only (never sent on proxy handshakes or WebSocket upgrades).
  - `transcription_language`: optional BCP 47 tag sent only on Speech transcription requests (including non-streaming retries), independent of `[ui] locale`.
- Ollama Cloud credentials: only HTTPS requests targeting `ollama.com` resolve the default Ollama Cloud API key; HTTP, localhost, custom endpoints, and lookalike hostnames never receive a default cloud key unless `api_key_env` or `credential_name` is set explicitly.

## Experience memory (fork, off by default)

With `experience_memory = true` under `[control]`, DeskDive keeps the steps of
the last 100 requests that finished without a failure in `experience.jsonl`
beside this file. When you ask for something close to one of them, the model
gets those steps as a note. It is only a hint: every step is still checked and
asks for Confirm as usual. Text that looks like a password or key is saved as
`type: (hidden)`. "Finished" only means no step failed, so a request the model gave
up on can be kept too. With `motor = "direct"` clicks are saved as screen positions,
which makes the hints weak when windows move.
Delete the file to forget everything.

## Saved tasks (fork, off by default)

With `saved_tasks = true` under `[control]`, a request can be saved under a name:

    deskdive task save "morning mail" "Open Gmail and read me the unread subjects"
    deskdive task save backup "Copy my photos to drive D" --at "weekdays 17:30"

Type or say `run morning mail` in the bar to start one. A task with a time starts
by itself while `deskdive run` is open, DeskDive is not paused or busy, and the
computer has had no input for a minute. If that takes more than 30 minutes, it
waits for its next day. Every step follows your usual Confirm rules, so a step
that needs one pauses DeskDive if nobody answers.

The same switch allows a queue: `queue: open my inbox; run backup; close Notepad`
does them in order. It stops when a request fails, needs a Confirm that does not
come, or you pause, stop or type something else. "Fails" means a step failed; if
the model only says it could not do something, the next request still starts.
Tasks are kept in `tasks.json`
beside this file. `deskdive task list` and `task delete` manage them.

## Private apps (fork, off by default, Windows only)

`private_apps = ["Chase", "1Password", "olk"]` under `[control]` blacks these apps
out of every screen image as it is taken, before a model, a phone or a saved frame
gets it. A name matches a program (`olk`) or words in a window title (`Chase` in a
browser tab, which hides that whole browser window). The names of the buttons in a
private window are not sent either, and Teach skips what you do there. If the
windows can't be listed, there is no image at all.

It hides too much rather than too little: a window that could be see-through does
not uncover a private one behind it, so a Terminal in front of a private window is
black as well. Minimize private apps to avoid that. It does not cover notifications, taskbar
previews, the fraction of a second in which a window closes or a page still has its
old title, the window title itself, or screen recordings, which stay on this
computer. DeskDive can't work in an app it can't see. Restart DeskDive after a
change.

## Undo (fork, off by default)

With `undo_steps = true` under `[control]`, type `undo` or `undo last 3` in the bar.
DeskDive reverses its own file actions directly: it moves a file back if its old
place is free, removes a copy if the copy and the original are both unchanged, and
removes a folder it made if it is empty. Typing and clicks go to the model as a
request to use the app's own undo, with the usual Confirms. Sent messages, closed
windows and anything the app can't undo stay as they are. It remembers the last 20
steps until DeskDive closes.

## Claude Code handoff (fork, off by default)

With `claude_handoff = true` under `[control]`, DeskDive can write a task down for
Claude Code when a script suits it better than clicking. It saves the text as
`handoff.md` beside this file and starts nothing. Run `deskdive handoff` in the
folder the work belongs in: it shows the full text, asks, and then opens Claude
Code with it, under Claude Code's own permissions. Text that looks like it holds a
password is refused. A new handoff replaces the old one. For the way back, give
Claude Code DeskDive's tools with `deskdive mcp`.

## Task reports (fork, off by default)

With `task_reports = true` under `[control]`, DeskDive adds one line per request
to `reports.jsonl` beside this file: the request, how it ended, how long it took,
and how many steps failed or needed a Confirm. `deskdive report` sums up the week
since Monday (or `--days 30`): where requests struggled, and which ones you ask
for most, as candidates for `deskdive task save`. Requests that look like they
hold a password are saved as `(hidden)`. Nothing is sent anywhere, and lines
older than 90 days are dropped.

## Phone approval (fork, off by default)

Approve some reviews from your phone while away from the desk. See
`SECURITY.md` for which ones, and `relay/README.md` to put the relay online.

```toml
[remote_approval]
enabled = false
relay_url = "https://approve.example.com"  # https, host name only; the passkey is tied to it
window_secs = 600             # how long a phone-approvable review waits, 10 to 600
max_requests_per_hour = 60
local_only_apps = ["Chase"]   # apps, or title words, that always need the desk
```

Pair a phone with `deskdive remote enroll` while DeskDive is closed, check with
`deskdive remote status`, unpair with `deskdive remote revoke`. If
`control.network_allowlist` is set, add the relay's host to it.
## Network proxies

Model HTTP requests and WebSocket upgrades honor `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` (and lowercase variants) plus `NO_PROXY`, supporting `http://` CONNECT tunnels and `socks5://` / `socks5h://` proxies. Unsupported proxy schemes fail cleanly without leaking credentials. Provider-configured `http_headers` are never attached to proxy handshakes or WebSocket upgrade requests. Connectivity probes used by `doctor` and `provider test` stay direct without auth headers.

## Upgrading from v0.3

Existing `v0.3` configs (`[profiles.*]` + string `[routing]`) continue to load automatically in `v0.4.2`. To convert your file to `version = 1` cleanly:

```sh
# Preview the exact unified diff without modifying anything
deskdive config migrate

# Apply the migration after saving a private backup
deskdive config migrate --apply
```

Run `deskdive config show --json` afterwards to verify the resolved providers and role bindings.
