# Security Policy

## Reporting a vulnerability

If you discover a security issue in DeskDive (for example, credential leakage in logs/diagnostics, bypass of the destructive confirmation gate, unintended input injection during paused/terminated states, or overlay spoofing), please report it privately via GitHub Security Advisories on `https://github.com/lymvista/DeskDive/security/advisories/new` instead of opening a public issue.

## Security model and boundaries

DeskDive is a desktop automation tool that observes the screen and injects mouse/keyboard input under user supervision:
- **Credentials**: API keys are loaded strictly from process environment variables or `~/.config/deskdive/env` and are redacted from debug output, logs, and diagnostics. Never place literal secrets in TOML config files.
- **Physical takeover & emergency stop**: Physical mouse movement over the deadband or keystrokes outside DeskDive immediately transition a running session to `Paused` and release held synthetic inputs. Pressing `Escape` twice or clicking `Stop` locks the session (`Terminated`).
- **Destructive action gate**: Potentially destructive intents or labels freeze execution in `Reviewing`, release held inputs, and require an explicit desktop click on `Confirm` before the deadline. Timeouts always discard the proposal cleanly. When the active overlay does not support local confirmation (for example, headless or non-confirming overlays), confirmation-gated actions fail immediately without entering `Reviewing` or applying input.
- **No remote confirmation**: MCP tools and remote model responses cannot confirm, bypass, or clear a `Reviewing` gate.
- **Fork, off by default: experience memory.** `experience_memory` stores the steps of finished requests on this machine and shows the closest one to the model as a labelled note. If a page once tricked the model into a step, that step can come back as a hint, so the usual gate and Confirm rules still apply to every step and the file can be deleted at any time.
- **Fork, off by default: saved tasks.** `saved_tasks` lets requests in `tasks.json` start at a set time with nobody watching. Each step has the same gate and Confirm rules as a request you type, so in `standard` mode ordinary clicks and typing run unattended. Any program that can write your config folder could add a task, just as it could change your settings. There is no command for other programs to start one.
- **Fork exception, off by default: phone approval.** With `[remote_approval] enabled = true` and a phone paired by `deskdive remote enroll` (which ends with a physical click on an on-screen card), some reviews can also be approved from that phone. DeskDive itself decides which: only reviews in an app you listed under `[control.app_trust]`, never in terminals, editors, Explorer or `local_only_apps`, never in sign-in or payment windows, and only Enter, Ctrl+W, Alt+F4, Tab, Escape, scrolls, plain typing, or clicks on a named button whose name has no money, delete, permission or install words. The phone must answer with a passkey that needs face, fingerprint or PIN; DeskDive checks the signature, the relay's web address, the passkey's site and a one-time challenge tied to the exact request, here, without trusting the relay. Two noes in a row stop phone requests until the next physical Confirm, and at most `max_requests_per_hour` are sent. A late yes still rechecks the screen; if it changed, the phone is asked again. Whoever controls the relay's web page could show you one action and ask you to sign another of these phone-approvable ones, which is why the riskiest actions always need the desk.

## Official distribution channels

Official DeskDive binaries, install scripts, and `SHA256SUMS` are published only from `https://github.com/lymvista/DeskDive` (GitHub Releases and `main`) and indexed at `https://lymvista.github.io/DeskDive/`. Third-party download websites and community-maintained packages are unaffiliated; verify downloaded archives against the release `SHA256SUMS` on GitHub Releases before running them.

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (for Windows release binaries built via GitHub Actions).

### Roles and responsibilities

- **Committers and Reviewers**: `@lymvista` (all external pull requests are reviewed before merge).
- **Approvers**: `@lymvista` (every release signing request requires manual approval).

All signing and source repository accounts require multi-factor authentication (MFA). Only release artifacts built directly from public source in this repository via GitHub Actions (`.github/workflows/release.yml`) are submitted for signing.

### Privacy policy

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

In practice, DeskDive sends screenshots, audio, or text prompts strictly to the model endpoints explicitly configured by the user (local loopback/LAN servers or user-configured API providers). DeskDive collects no analytics, telemetry, or crash reports of its own.

