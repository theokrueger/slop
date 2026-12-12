use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::theme::Rgb;

pub const DEFAULT_CONFIG_TOML: &str = include_str!("../qw.toml");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Command used by Ctrl+G. Arguments are shell-style quoted, not evaluated.
    pub editor: String,
    pub theme: ThemeConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            editor: "emacs -nw".to_owned(),
            theme: ThemeConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    pub fg: Rgb,
    pub bg: Rgb,
    pub accent: Rgb,
    pub highlight: Rgb,
    pub tool_bg: Rgb,
    pub user_bg: Rgb,
    pub sys_bg: Rgb,
    pub err_bg: Rgb,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            fg: Rgb::new(0xff, 0xff, 0xff),
            bg: Rgb::new(0x00, 0x00, 0x00),
            accent: Rgb::new(0xaa, 0x75, 0x9f),
            highlight: Rgb::new(0xff, 0xff, 0xff),
            tool_bg: Rgb::new(0xa3, 0xbe, 0x8c),
            user_bg: Rgb::new(0x62, 0x74, 0x8a),
            sys_bg: Rgb::new(0xd8, 0xa1, 0xb6),
            err_bg: Rgb::new(0xe6, 0x98, 0x98),
        }
    }
}

impl Config {
    /// Load `~/.config/qw.toml`, creating it from the bundled defaults when
    /// it does not exist. Existing configuration is never overwritten.
    pub fn load() -> anyhow::Result<Self> {
        let Some(path) = Self::default_path() else {
            return Ok(Self::default());
        };
        Self::load_from(&path)
    }

    /// Write the bundled default configuration without starting the TUI.
    /// Unlike automatic first-launch creation, this replaces an existing file.
    pub fn init() -> anyhow::Result<(PathBuf, InitConfigStatus)> {
        let path =
            Self::default_path().context("could not determine the default configuration path")?;
        let status = Self::init_at(&path)?;
        Ok((path, status))
    }

    fn init_at(path: &Path) -> anyhow::Result<InitConfigStatus> {
        let status = if path.exists() {
            InitConfigStatus::Overwritten
        } else {
            InitConfigStatus::Created
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create config directory {}", parent.display())
            })?;
        }
        std::fs::write(path, DEFAULT_CONFIG_TOML)
            .with_context(|| format!("failed to write default config {}", path.display()))?;
        Ok(status)
    }

    fn load_from(path: &Path) -> anyhow::Result<Self> {
        Self::ensure_default_file(path)?;
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        Self::from_toml(&text).with_context(|| format!("failed to load config {}", path.display()))
    }

    fn ensure_default_file(path: &Path) -> anyhow::Result<InitConfigStatus> {
        if path.exists() {
            return Ok(InitConfigStatus::AlreadyExists);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create config directory {}", parent.display())
            })?;
        }

        // create_new closes the race between concurrent first launches and
        // guarantees initialization cannot replace a user's configuration.
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(DEFAULT_CONFIG_TOML.as_bytes()) {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    return Err(error).with_context(|| {
                        format!("failed to write default config {}", path.display())
                    });
                }
                Ok(InitConfigStatus::Created)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Ok(InitConfigStatus::AlreadyExists)
            }
            Err(error) => Err(error)
                .with_context(|| format!("failed to create default config {}", path.display())),
        }
    }

    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text).context("invalid TOML")?;
        match shell_words::split(&config.editor) {
            Ok(parts) if !parts.is_empty() => Ok(config),
            Ok(_) => anyhow::bail!("editor must not be empty"),
            Err(error) => anyhow::bail!("invalid editor command: {error}"),
        }
    }

    pub fn default_path() -> Option<PathBuf> {
        directories::BaseDirs::new()
            .map(|directories| directories.home_dir().join(".config").join("qw.toml"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitConfigStatus {
    Created,
    Overwritten,
    AlreadyExists,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_config_matches_defaults() {
        assert_eq!(
            Config::from_toml(DEFAULT_CONFIG_TOML).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn empty_and_partial_configs_use_defaults() {
        assert_eq!(Config::from_toml("").unwrap(), Config::default());

        let config = Config::from_toml("[theme]\naccent = \"#ff0000\"\n").unwrap();
        assert_eq!(config.theme.accent, Rgb::new(255, 0, 0));
        assert_eq!(config.theme.fg, ThemeConfig::default().fg);
        assert_eq!(config.theme.bg, ThemeConfig::default().bg);
        assert_eq!(config.theme.highlight, ThemeConfig::default().highlight);
        assert_eq!(config.editor, "emacs -nw");
    }

    #[test]
    fn first_load_creates_defaults_and_never_overwrites_existing_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("qw.toml");

        let config = Config::load_from(&path).unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG_TOML);
        assert_eq!(
            Config::ensure_default_file(&path).unwrap(),
            InitConfigStatus::AlreadyExists
        );

        let custom = "editor = \"custom-editor\"\n[theme]\naccent = \"#010203\"\n";
        std::fs::write(&path, custom).unwrap();
        assert_eq!(
            Config::ensure_default_file(&path).unwrap(),
            InitConfigStatus::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
        assert_eq!(
            Config::load_from(&path).unwrap().theme.accent,
            Rgb::new(1, 2, 3)
        );
    }

    #[test]
    fn explicit_init_replaces_existing_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qw.toml");
        std::fs::write(&path, "editor = \"custom\"").unwrap();

        assert_eq!(
            Config::init_at(&path).unwrap(),
            InitConfigStatus::Overwritten
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG_TOML);
        assert_eq!(Config::load_from(&path).unwrap(), Config::default());
    }

    #[test]
    fn invalid_colors_and_unknown_fields_are_errors() {
        assert!(Config::from_toml("[theme]\nfg = \"red\"\n").is_err());
        assert!(Config::from_toml("[theme]\nunknown = true\n").is_err());
        assert!(Config::from_toml("editor = \"\"").is_err());
        assert!(Config::from_toml("editor = \"'unclosed\"").is_err());
    }
}
