pub mod audio;
pub mod audit;
pub mod bench;
pub mod cli;
pub mod config;
pub mod connect;
pub mod control;
pub mod daemon;
pub mod desktop;
pub mod diagnostics;
pub mod escalation;
pub mod frame;
pub mod host;
pub mod i18n;
pub mod mcp;
pub mod models;
pub mod net_allow;
pub mod ocr;
pub mod overlay;
pub mod recording;
pub mod remote;
pub mod screenshots;
#[cfg(target_os = "linux")]
pub mod session;
pub mod teach;
pub mod telemetry;
pub mod tray;
pub mod trust_advice;
pub mod tui;
pub mod uia;
#[rustfmt::skip]
pub mod ui_copy;
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/fixtures/xvfb.rs"]
mod xvfb;
