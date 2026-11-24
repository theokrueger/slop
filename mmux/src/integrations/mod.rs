//! Read-only probes for well-known programs that can host mmux agents.
//!
//! Integrations never edit another program's configuration. They report a
//! verdict that the daemon logs and the TUI can show, together with copy-paste
//! remediation.

pub mod pi;

pub use pi::{IntegrationStatus, MemoryReadiness};

/// Probes every integration. Cheap enough to run once at daemon start.
pub fn check_all(config: &crate::config::Config) -> Vec<IntegrationStatus> {
    vec![IntegrationStatus {
        name: "pi",
        readiness: pi::check(config),
    }]
}
