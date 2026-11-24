use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::theme::Appearance;

/// The canonical default configuration, also used by `mmux --print-default-config`.
pub const DEFAULT_CONFIG_TOML: &str = include_str!("../mmux.toml");

pub const DEFAULT_ROWS: u16 = 30;
pub const DEFAULT_COLS: u16 = 100;

/// Top-level mmux configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct Config {
    pub terminal: TerminalConfig,
    pub workspace: WorkspaceConfig,
    pub integrations: IntegrationsConfig,
    pub memory: MemoryConfig,
}

impl Config {
    /// Loads the configuration from `path`, or from `~/.config/mmux.toml`
    /// when one exists. Without a config file, mmux uses sensible defaults.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        match path {
            Some(path) => Self::load_file(path),
            None => match Self::default_path() {
                Some(path) if path.is_file() => Self::load_file(&path),
                _ => Ok(Self::default()),
            },
        }
    }

    fn load_file(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let error = match Self::from_toml(&text) {
            Ok(config) => return Ok(config),
            Err(error) => error,
        };
        // The previous web mmux used the same path with a different shape.
        // Migrate only documents that actually have the old sections.
        if looks_like_legacy_config(&text)
            && let Some(config) = Self::from_legacy(&text)
        {
            eprintln!(
                "mmux: {} uses the old web-multiplexer configuration; \
                 using migrated settings. Regenerate it with: \
                 mmux --print-default-config > {}",
                path.display(),
                path.display()
            );
            return Ok(config);
        }
        Err(error).with_context(|| format!("failed to load config {}", path.display()))
    }

    /// Best-effort migration of the previous web version's configuration.
    /// Terminal size/palette and workspace root carry over; everything else
    /// uses current defaults.
    fn from_legacy(text: &str) -> Option<Self> {
        let legacy: LegacyConfig = toml::from_str(text).ok()?;
        let defaults = Self::default();
        let config = Self {
            terminal: legacy.terminal.unwrap_or(defaults.terminal),
            workspace: legacy.workspace.unwrap_or(defaults.workspace),
            integrations: defaults.integrations,
            memory: defaults.memory,
        };
        config.validate().ok()?;
        Some(config)
    }

    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text).context("invalid TOML")?;
        config
            .validate()
            .map_err(|message| anyhow::anyhow!(message))?;
        Ok(config)
    }

    /// The default config location: `~/.config/mmux.toml`.
    pub fn default_path() -> Option<PathBuf> {
        directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".config").join("mmux.toml"))
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(5..=500).contains(&self.terminal.rows) {
            return Err("terminal.rows must be between 5 and 500".into());
        }
        if !(10..=1000).contains(&self.terminal.cols) {
            return Err("terminal.cols must be between 10 and 1000".into());
        }
        if self.workspace.root.as_os_str().is_empty() {
            return Err("workspace.root must not be empty".into());
        }
        if self.integrations.pi.agent_dir.as_os_str().is_empty() {
            return Err("integrations.pi.agent_dir must not be empty".into());
        }
        self.memory.validate()?;
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
struct LegacyConfig {
    #[serde(default)]
    terminal: Option<TerminalConfig>,
    #[serde(default)]
    workspace: Option<WorkspaceConfig>,
}

fn looks_like_legacy_config(text: &str) -> bool {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return false;
    };
    value.get("server").is_some()
        || value.get("auth").is_some()
        || value
            .get("new_project")
            .and_then(|new_project| new_project.get("panes"))
            .is_some()
}

/// Validates a user-visible project or pane label.
pub fn validate_label(label: &str) -> Result<(), String> {
    let label = label.trim();
    if label.is_empty() {
        return Err("must not be empty".into());
    }
    if label.chars().count() > 80 {
        return Err("must be at most 80 characters".into());
    }
    if label.chars().any(char::is_control) {
        return Err("must not contain control characters".into());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalConfig {
    /// Size used before the first client reports its viewport.
    pub rows: u16,
    pub cols: u16,
    /// Fixed palette reported to child programs that query terminal colors.
    pub appearance: Appearance,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            rows: DEFAULT_ROWS,
            cols: DEFAULT_COLS,
            appearance: Appearance::Dark,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceConfig {
    /// Root for the new-project directory prompt. `~` is expanded.
    pub root: PathBuf,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from("~"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct IntegrationsConfig {
    pub pi: PiConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PiConfig {
    /// Directory containing pi's `mcp.json`. mmux only reads it.
    pub agent_dir: PathBuf,
}

impl Default for PiConfig {
    fn default() -> Self {
        Self {
            agent_dir: PathBuf::from("~/.pi/agent"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    pub enabled: bool,
    /// Maximum size of one document, in bytes.
    pub max_doc_bytes: usize,
    /// Previous versions kept per document; 0 disables history.
    pub history_versions: usize,
    /// Allow agents to write through MCP. Reads are always allowed.
    pub agent_writes: bool,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_doc_bytes: 65_536,
            history_versions: 20,
            agent_writes: true,
        }
    }
}

impl MemoryConfig {
    fn validate(&self) -> Result<(), String> {
        if !(1024..=4 * 1024 * 1024).contains(&self.max_doc_bytes) {
            return Err("memory.max_doc_bytes must be between 1024 and 4194304".into());
        }
        if self.history_versions > 100 {
            return Err("memory.history_versions must be at most 100".into());
        }
        Ok(())
    }
}

/// A pane definition, used by persisted layouts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PaneConfig {
    /// Program and arguments. An empty list starts `$SHELL`.
    #[serde(default)]
    pub command: Vec<String>,
    /// Extra environment variables for this pane.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl PaneConfig {
    pub fn shell() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_config_matches_defaults() {
        let parsed = Config::from_toml(DEFAULT_CONFIG_TOML).expect("mmux.toml must parse");
        assert_eq!(parsed, Config::default());
    }

    #[test]
    fn empty_document_uses_defaults() {
        let parsed = Config::from_toml("").expect("empty config is valid");
        assert_eq!(parsed, Config::default());
    }

    #[test]
    fn migrates_the_old_web_configuration() {
        let text = r#"
            [server]
            bind = "127.0.0.1:8787"

            [auth]
            pam_service = "login"

            [terminal]
            appearance = "light"

            [workspace]
            root = "/tmp"

            [[new_project.panes]]
            slot = "top-left"
            command = ["sh", "-c", "echo hi"]

            [[new_project.panes]]
            slot = "bottom-right"
            command = []
        "#;
        assert!(Config::from_toml(text).is_err());
        let migrated = Config::from_legacy(text).expect("legacy config migrates");
        assert_eq!(migrated.terminal.appearance, Appearance::Light);
        assert_eq!(migrated.workspace.root, PathBuf::from("/tmp"));
        assert_eq!(migrated.memory, MemoryConfig::default());
    }

    #[test]
    fn does_not_migrate_unrelated_documents() {
        assert!(!looks_like_legacy_config("[terminal]\nnope = 1\n"));
        assert!(!looks_like_legacy_config("not toml"));
    }

    #[test]
    fn rejects_out_of_range_sizes() {
        let err = Config::from_toml("[terminal]\nrows = 2\n").unwrap_err();
        assert!(format!("{err:#}").contains("terminal.rows"));
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = format!(
            "{:#}",
            Config::from_toml("[terminal]\nprot = 1\n").unwrap_err()
        );
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn removed_settings_are_rejected() {
        for text in [
            "[new_project]\ncommand = []\n",
            "[pane]\ncommand = []\n",
            "[logging]\nfilter = \"mmux=info\"\n",
            "[memory]\ndir = \"/tmp\"\n",
            "[memory]\npi_agent_dir = \"/tmp\"\n",
        ] {
            assert!(Config::from_toml(text).is_err(), "{text}");
        }
    }

    #[test]
    fn validates_integration_paths() {
        let err = Config::from_toml("[integrations.pi]\nagent_dir = \"\"\n").unwrap_err();
        assert!(
            format!("{err:#}").contains("integrations.pi.agent_dir"),
            "{err:#}"
        );
    }
}
