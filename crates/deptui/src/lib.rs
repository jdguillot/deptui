//! Library re-exports for integration tests and the binary. The TUI's
//! own modules live here; the headless machinery (deploy runner, flake
//! discovery, probes, ssh) lives in `deptui-core` and is re-exported
//! under the same names so `crate::host::…`-style paths keep working
//! throughout the TUI code.

pub use deptui_core::{askpass, deploy, flake, host, localhost, probe, ssh};

pub mod agentclient;
pub mod app;
pub mod copysel;
pub mod event;
pub mod joblog;
pub mod secret;
pub mod settings;
pub mod theme;
pub mod ui;
