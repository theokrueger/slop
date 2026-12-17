//! Built-in programs a pane can open.

use uuid::Uuid;

use crate::config::PaneConfig;

const SESSION_ID_KEY: &str = "session_id";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaneIntegration {
    /// Pane that hosts the integration selector until one is chosen. This is
    /// the default so a project can be laid out before any integration is
    /// committed to a pane.
    #[default]
    Select,
    /// Shell pane using the configured shell.
    Bash,
    /// pi with a session id owned by this pane.
    Pi,
    /// qw harness.
    Qw,
    /// Emacs in terminal mode.
    Emacs,
}

impl PaneIntegration {
    /// Integrations a selector pane can chainload. `Select` is intentionally
    /// absent: choosing it would leave the pane as a selector.
    pub const ALL: [Self; 4] = [Self::Bash, Self::Pi, Self::Qw, Self::Emacs];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Select => "select",
            Self::Bash => "bash",
            Self::Pi => "pi",
            Self::Qw => "qw",
            Self::Emacs => "emacs",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "select" => Some(Self::Select),
            "bash" => Some(Self::Bash),
            "pi" => Some(Self::Pi),
            "qw" => Some(Self::Qw),
            "emacs" => Some(Self::Emacs),
            _ => None,
        }
    }

    /// The integration a pane was created from, if any.
    pub fn from_config(config: &PaneConfig) -> Option<Self> {
        config.integration.as_deref().and_then(Self::parse)
    }

    pub fn is_selector(self) -> bool {
        matches!(self, Self::Select)
    }

    /// Label shown in the selector.
    pub fn label(self, shell: &str) -> String {
        match self {
            Self::Select => "select".to_owned(),
            Self::Bash => shell.to_owned(),
            Self::Pi => "pi".to_owned(),
            Self::Qw => "qw".to_owned(),
            Self::Emacs => "emacs".to_owned(),
        }
    }

    /// Fresh pane definition, including any metadata the integration needs.
    pub fn create(self) -> PaneConfig {
        let mut pane = PaneConfig {
            integration: Some(self.id().to_owned()),
            ..Default::default()
        };
        if matches!(self, Self::Pi) {
            pane.metadata
                .insert(SESSION_ID_KEY.into(), Uuid::new_v4().to_string());
        }
        pane
    }

    /// Resolves a pane's command from its stored integration metadata.
    pub fn apply(self, pane: &mut PaneConfig) {
        match self {
            Self::Select | Self::Bash => {}
            Self::Pi => {
                let session = pane
                    .metadata
                    .entry(SESSION_ID_KEY.into())
                    .or_insert_with(|| Uuid::new_v4().to_string())
                    .clone();
                pane.command = vec!["pi".into(), "--session-id".into(), session];
            }
            Self::Qw if pane.command.is_empty() => {
                pane.command = vec!["qw".into()];
            }
            Self::Emacs if pane.command.is_empty() => {
                pane.command = vec!["emacs".into(), "-nw".into()];
            }
            Self::Qw | Self::Emacs => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_keeps_its_session_id() {
        let mut pane = PaneIntegration::Pi.create();
        let session = pane.metadata.get("session_id").cloned().unwrap();
        PaneIntegration::Pi.apply(&mut pane);
        assert_eq!(
            pane.command,
            vec!["pi".to_owned(), "--session-id".to_owned(), session.clone()]
        );

        PaneIntegration::Pi.apply(&mut pane);
        assert_eq!(pane.metadata.get("session_id"), Some(&session));
        assert_eq!(PaneIntegration::parse("pi"), Some(PaneIntegration::Pi));
    }

    #[test]
    fn bash_creates_a_pane_without_a_command() {
        let pane = PaneIntegration::Bash.create();
        assert_eq!(pane.integration.as_deref(), Some("bash"));
        assert!(pane.command.is_empty());
        assert_eq!(PaneIntegration::Bash.label("zsh"), "zsh");
        assert_eq!(PaneIntegration::ALL[0], PaneIntegration::Bash);
    }

    #[test]
    fn each_pi_pane_gets_its_own_session_id() {
        let mut first = PaneIntegration::Pi.create();
        let mut second = PaneIntegration::Pi.create();
        assert_ne!(
            first.metadata.get("session_id"),
            second.metadata.get("session_id")
        );
        PaneIntegration::Pi.apply(&mut first);
        PaneIntegration::Pi.apply(&mut second);
        assert_eq!(first.command[2], first.metadata["session_id"]);
        assert_eq!(second.command[2], second.metadata["session_id"]);
    }

    #[test]
    fn qw_opens_the_harness() {
        let mut pane = PaneIntegration::Qw.create();
        PaneIntegration::Qw.apply(&mut pane);
        assert_eq!(pane.integration.as_deref(), Some("qw"));
        assert_eq!(pane.command, vec!["qw".to_owned()]);
        assert_eq!(PaneIntegration::parse("qw"), Some(PaneIntegration::Qw));
        assert_eq!(PaneIntegration::Qw.label("bash"), "qw");
        assert!(PaneIntegration::ALL.contains(&PaneIntegration::Qw));
    }

    #[test]
    fn emacs_runs_in_terminal_mode() {
        let mut pane = PaneIntegration::Emacs.create();
        PaneIntegration::Emacs.apply(&mut pane);
        assert_eq!(pane.integration.as_deref(), Some("emacs"));
        assert_eq!(pane.command, vec!["emacs".to_owned(), "-nw".to_owned()]);
        assert_eq!(
            PaneIntegration::parse("emacs"),
            Some(PaneIntegration::Emacs)
        );
        assert_eq!(PaneIntegration::Emacs.label("bash"), "emacs");
    }

    #[test]
    fn restore_preserves_saved_arguments() {
        for (integration, command) in [
            (
                PaneIntegration::Qw,
                vec!["qw".to_owned(), "--resume".to_owned()],
            ),
            (
                PaneIntegration::Emacs,
                vec!["emacs".to_owned(), "-nw".to_owned(), "notes.org".to_owned()],
            ),
        ] {
            let mut pane = integration.create();
            pane.command = command.clone();
            integration.apply(&mut pane);
            assert_eq!(pane.command, command);
        }
    }

    #[test]
    fn unknown_ids_are_ignored() {
        assert_eq!(PaneIntegration::parse("nope"), None);
    }

    #[test]
    fn select_is_the_default_and_does_not_run_a_program() {
        let mut pane = PaneIntegration::default().create();
        assert_eq!(pane.integration.as_deref(), Some("select"));
        assert!(pane.command.is_empty());
        PaneIntegration::Select.apply(&mut pane);
        assert!(pane.command.is_empty());
        assert_eq!(
            PaneIntegration::from_config(&pane),
            Some(PaneIntegration::Select)
        );
        assert!(PaneIntegration::Select.is_selector());
        assert!(!PaneIntegration::ALL.contains(&PaneIntegration::Select));
    }

    #[test]
    fn metadata_round_trips_and_rebuilds_the_command() {
        let mut pane = PaneIntegration::Pi.create();
        PaneIntegration::Pi.apply(&mut pane);
        let expected = pane.command.clone();
        let json = serde_json::to_string(&pane).unwrap();
        let mut decoded: PaneConfig = serde_json::from_str(&json).unwrap();
        decoded.command.clear();
        PaneIntegration::Pi.apply(&mut decoded);
        assert_eq!(decoded.integration.as_deref(), Some("pi"));
        assert_eq!(decoded.metadata, pane.metadata);
        assert_eq!(decoded.command, expected);
    }
}
