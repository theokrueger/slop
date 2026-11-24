//! Integration checks and pane launchers.
//!
//! Probes are read-only and never edit another program's configuration. Pane
//! launchers describe the programs a new pane can open.

pub mod pane;
pub mod pi;

pub use pane::PaneIntegration;
pub use pi::{IntegrationStatus, MemoryReadiness};

/// Probes every integration. Cheap enough to run once at daemon start.
pub fn check_all(config: &crate::config::Config) -> Vec<IntegrationStatus> {
    vec![IntegrationStatus {
        name: "pi",
        readiness: pi::check(config),
    }]
}
