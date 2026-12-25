#![forbid(unsafe_code)]

pub mod app;
mod ascii;
pub mod aside;
pub mod blocks;
pub mod chat;
pub mod commands;
pub mod compaction;
pub mod config;
pub mod editor;
pub mod external_editor;
pub mod git;
pub mod goal;
pub mod harness;
pub mod highlight;
pub mod images;
pub mod mcp;
pub mod menu;
pub mod open;
pub mod processes;
pub mod providers;
pub mod runtime;
pub mod session;
mod storage;
pub mod subagents;
pub mod system_prompt;
#[cfg(test)]
mod test_http;
pub mod theme;
pub mod tools;
pub mod tps;
pub mod tree;
pub mod ui;
