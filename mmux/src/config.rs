use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::theme::Appearance;

/// The canonical default configuration, also used by `mmux --print-default-config`.
pub const DEFAULT_CONFIG_TOML: &str = include_str!("../config.example.toml");

pub const DEFAULT_ROWS: u16 = 30;
pub const DEFAULT_COLS: u16 = 100;
pub const DEFAULT_LOG_FILTER: &str = "mmux=info";

/// Top-level mmux configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct Config {
    pub terminal: TerminalConfig,
    pub workspace: WorkspaceConfig,
    pub new_project: NewProjectConfig,
    pub pane: PaneDefaults,
    pub logging: LoggingConfig,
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
        if let Ok(config) = Self::from_toml(&text) {
            return Ok(config);
        }
        // The previous web-based mmux used the same config path with a
        // different shape. Keep upgrading painless without silently accepting
        // arbitrary unknown keys: only a document that actually has the old
        // sections is migrated.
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
        Self::from_toml(&text).with_context(|| format!("failed to load config {}", path.display()))
    }

    /// Best-effort migration of the previous web version's configuration. The
    /// new layout is one pane per project, so the first old pane's command is
    /// kept; every other old pane is left in the backed-up file.
    fn from_legacy(text: &str) -> Option<Self> {
        let legacy: LegacyConfig = toml::from_str(text).ok()?;
        let defaults = Self::default();
        let first_pane = legacy
            .new_project
            .and_then(|new_project| new_project.panes.into_iter().next());
        let (command, pane) = match first_pane {
            Some(pane) => (
                pane.command,
                (!pane.env.is_empty()).then_some(PaneTemplate { env: pane.env }),
            ),
            None => (defaults.new_project.command.clone(), None),
        };
        let config = Self {
            terminal: legacy.terminal.unwrap_or(defaults.terminal),
            workspace: legacy.workspace.unwrap_or(defaults.workspace),
            new_project: NewProjectConfig { command, pane },
            pane: defaults.pane,
            logging: legacy.logging.unwrap_or(defaults.logging),
            memory: legacy.memory.unwrap_or(defaults.memory),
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
        if self.logging.filter.trim().is_empty() {
            return Err("logging.filter must not be empty".into());
        }
        if self.workspace.root.as_os_str().is_empty() {
            return Err("workspace.root must not be empty".into());
        }
        validate_command("new_project.command", &self.new_project.command)?;
        validate_command("pane.command", &self.pane.command)?;
        for (index, pane) in [&self.new_project.pane, &self.pane.pane].iter().enumerate() {
            if let Some(pane) = pane {
                validate_env(&format!("pane[{index}].env"), &pane.env)?;
            }
        }
        self.memory.validate()?;
        Ok(())
    }
}

fn validate_command(name: &str, command: &[String]) -> Result<(), String> {
    if let Some(program) = command.first() {
        if program.is_empty() {
            return Err(format!("{name} must not start with an empty string"));
        }
        if command.iter().any(|arg| arg.contains('\0')) {
            return Err(format!("{name} contains a NUL byte"));
        }
    }
    Ok(())
}

fn validate_env(name: &str, env: &BTreeMap<String, String>) -> Result<(), String> {
    if env.keys().any(|key| key.is_empty() || key.contains('=')) {
        return Err(format!("{name} contains an invalid variable name"));
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
struct LegacyConfig {
    #[serde(default)]
    terminal: Option<TerminalConfig>,
    #[serde(default)]
    workspace: Option<WorkspaceConfig>,
    #[serde(default)]
    new_project: Option<LegacyNewProject>,
    #[serde(default)]
    memory: Option<MemoryConfig>,
    #[serde(default)]
    logging: Option<LoggingConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct LegacyNewProject {
    #[serde(default)]
    panes: Vec<LegacyPane>,
}

#[derive(Debug, Default, Deserialize)]
struct LegacyPane {
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub filter: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            filter: DEFAULT_LOG_FILTER.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NewProjectConfig {
    /// Command for the first pane of a new project. An empty command starts
    /// `$SHELL`. `{session_id}` is replaced once per pane.
    pub command: Vec<String>,
    /// Optional per-pane environment variables for that first pane.
    pub pane: Option<PaneTemplate>,
}

impl Default for NewProjectConfig {
    fn default() -> Self {
        Self {
            command: vec!["pi".into(), "--session-id".into(), "{session_id}".into()],
            pane: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PaneDefaults {
    /// Command used when splitting a pane. An empty command starts `$SHELL`.
    pub command: Vec<String>,
    /// Optional environment variables for split panes.
    pub pane: Option<PaneTemplate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PaneTemplate {
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// A pane definition, used by the config template and by persisted layouts.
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    pub enabled: bool,
    pub dir: Option<PathBuf>,
    pub max_doc_bytes: usize,
    pub history_versions: usize,
    pub agent_writes: AgentWrites,
    pub pi_agent_dir: PathBuf,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: None,
            max_doc_bytes: 65_536,
            history_versions: 20,
            agent_writes: AgentWrites::Explicit,
            pi_agent_dir: PathBuf::from("~/.pi/agent"),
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
        if self.pi_agent_dir.as_os_str().is_empty() {
            return Err("memory.pi_agent_dir must not be empty".into());
        }
        if self
            .dir
            .as_ref()
            .is_some_and(|dir| dir.as_os_str().is_empty())
        {
            return Err("memory.dir must not be empty when set".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentWrites {
    Explicit,
    Deny,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_matches_defaults() {
        let parsed = Config::from_toml(DEFAULT_CONFIG_TOML).expect("example config must parse");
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
        assert_eq!(migrated.new_project.command, vec!["sh", "-c", "echo hi"]);
        assert_eq!(migrated.terminal.appearance, Appearance::Light);
        assert_eq!(migrated.workspace.root, PathBuf::from("/tmp"));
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
    fn validates_commands_and_env() {
        let err = Config::from_toml("[new_project]\ncommand = [\"\"]\n").unwrap_err();
        assert!(format!("{err:#}").contains("empty string"));
        let err = Config::from_toml("[pane.pane.env]\n\"BAD=1\" = \"x\"\n").unwrap_err();
        assert!(format!("{err:#}").contains("invalid variable"));
    }
}
