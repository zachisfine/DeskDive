pub mod audio;
pub mod bench;
pub mod cli;
pub mod config;
pub mod connect;
pub mod context;
pub mod control;
pub mod daemon;
mod decimal;
pub mod desktop;
pub mod diagnostics;
pub mod frame;
pub mod host;
pub mod i18n;
pub mod logging;
pub mod mcp;
pub mod models;
pub mod overlay;
mod private_fs;
pub mod recording;
pub mod screenshots;
#[cfg(target_os = "linux")]
pub mod session;
pub mod session_events;
pub mod subprocess;
pub mod surface;
pub mod telemetry;
pub mod tray;
pub mod tui;
#[rustfmt::skip]
pub mod ui_copy;
mod utc;
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/fixtures/xvfb.rs"]
mod xvfb;
