use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::theme::Appearance;

/// The canonical default configuration, also used by `mmux --print-default-config`.
pub const DEFAULT_CONFIG_TOML: &str = include_str!("../mmux.toml");

pub const DEFAULT_ROWS: u16 = 30;
pub const DEFAULT_COLS: u16 = 100;
pub const DEFAULT_SHELL: &str = "bash";

/// Scrollback lines each pane keeps. `0` turns the history off.
pub const DEFAULT_HISTORY: u32 = 2000;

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
        Self::from_toml(&text).with_context(|| format!("failed to load config {}", path.display()))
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
        if self.terminal.history > 200_000 {
            return Err("terminal.history must be at most 200000".into());
        }
        if self.workspace.root.as_os_str().is_empty() {
            return Err("workspace.root must not be empty".into());
        }
        if self.integrations.pi.agent_dir.as_os_str().is_empty() {
            return Err("integrations.pi.agent_dir must not be empty".into());
        }
        if self.integrations.bash.command.trim().is_empty() {
            return Err("integrations.bash.command must not be empty".into());
        }
        if self
            .integrations
            .bash
            .command
            .chars()
            .any(char::is_whitespace)
        {
            return Err("integrations.bash.command must be a single program name or path".into());
        }
        if self.integrations.bash.command.contains('\0') {
            return Err("integrations.bash.command must not contain a NUL byte".into());
        }
        self.memory.validate()?;
        Ok(())
    }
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
    /// Lines of scrollback kept per pane; `0` disables the history.
    pub history: u32,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            rows: DEFAULT_ROWS,
            cols: DEFAULT_COLS,
            appearance: Appearance::Dark,
            history: DEFAULT_HISTORY,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceConfig {
    /// Base for relative paths; fallback when no project is active.
    /// `~` is expanded.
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
    pub bash: BashConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BashConfig {
    /// Program name or path used by the bash pane integration; no arguments.
    pub command: String,
}

impl Default for BashConfig {
    fn default() -> Self {
        Self {
            command: DEFAULT_SHELL.into(),
        }
    }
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
    /// Integration used to edit a memory document. It must support opening
    /// files; currently only `emacs`.
    pub editor: String,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_doc_bytes: 65_536,
            history_versions: 20,
            agent_writes: true,
            editor: "emacs".into(),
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
        if self.editor != "emacs" {
            return Err("memory.editor must be a file-capable integration (emacs)".into());
        }
        Ok(())
    }
}

/// A pane definition, used by persisted layouts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PaneConfig {
    /// Integration this pane was opened from, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration: Option<String>,
    /// Program and arguments. An empty list uses the configured shell.
    #[serde(default)]
    pub command: Vec<String>,
    /// Extra environment variables for this pane.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Integration state kept across restarts (for example a session id).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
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
    fn rejects_out_of_range_sizes() {
        let err = Config::from_toml("[terminal]\nrows = 2\n").unwrap_err();
        assert!(format!("{err:#}").contains("terminal.rows"));
    }

    #[test]
    fn history_accepts_any_reasonable_depth() {
        let off = Config::from_toml("[terminal]\nhistory = 0\n").ok();
        assert_eq!(off.map(|config| config.terminal.history), Some(0));
        let deep = Config::from_toml("[terminal]\nhistory = 50000\n").ok();
        assert_eq!(deep.map(|config| config.terminal.history), Some(50_000));
        let err = format!(
            "{:#}",
            Config::from_toml("[terminal]\nhistory = 400000\n").unwrap_err()
        );
        assert!(err.contains("terminal.history"), "{err}");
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
    fn validates_integration_settings() {
        let err = Config::from_toml("[integrations.pi]\nagent_dir = \"\"\n").unwrap_err();
        assert!(
            format!("{err:#}").contains("integrations.pi.agent_dir"),
            "{err:#}"
        );
        let err = Config::from_toml("[integrations.bash]\ncommand = \"\"\n").unwrap_err();
        assert!(
            format!("{err:#}").contains("integrations.bash.command"),
            "{err:#}"
        );
        let err = Config::from_toml("[integrations.bash]\ncommand = \"bash -l\"\n").unwrap_err();
        assert!(format!("{err:#}").contains("single program"), "{err:#}");
        let err = Config::from_toml("[memory]\neditor = \"\"\n").unwrap_err();
        assert!(format!("{err:#}").contains("memory.editor"), "{err:#}");
        let err = Config::from_toml("[memory]\neditor = \"pi\"\n").unwrap_err();
        assert!(format!("{err:#}").contains("memory.editor"), "{err:#}");
    }
}
