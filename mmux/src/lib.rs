//! mmux: a persistent, tmux-like TUI multiplexer for agents.
//!
//! A single daemon owns every PTY and all terminal state. Clients are thin
//! viewers: disconnecting one never stops a pane, and several clients can
//! attach to the same session at once.
//!
//! The daemon owns the screen and streams terminal updates to clients.

pub mod client;
mod clipboard;
pub mod config;
pub mod daemon;
mod fsutil;
pub mod integrations;
pub mod memory;
pub mod persistence;
pub mod protocol;
pub mod server;
pub mod session;
pub mod theme;
pub mod ui;
