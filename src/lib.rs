//! Safe, fast multi-account switcher for Codex CLI / ChatGPT desktop.

pub mod appserver;
pub mod cli;
pub mod doctor;
pub mod fsutil;
pub mod jwtinfo;
pub mod login;
pub mod paths;
pub mod probe;
pub mod procs;
pub mod store;
pub mod switch;
pub mod tui;

pub const VERSION: &str = "0.1.0";
