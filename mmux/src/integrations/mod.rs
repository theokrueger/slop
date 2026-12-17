//! Integration checks and pane launchers.
//!
//! Probes are read-only and never edit another program's configuration. Pane
//! launchers describe the programs a new pane can open.

pub mod pane;

pub use pane::PaneIntegration;
