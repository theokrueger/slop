use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::theme::Rgb;

pub const DEFAULT_CONFIG_TOML: &str = include_str!("../qw.toml");

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub general: GeneralConfig,
    pub theme: ThemeConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    /// Command used by Ctrl+G. Arguments are shell-style quoted, not evaluated.
    pub editor: String,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            editor: "emacs -nw".to_owned(),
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
    pub fg_light: Rgb,
    pub tool_bg: Rgb,
    pub user_bg: Rgb,
    pub sys_bg: Rgb,
    pub err_bg: Rgb,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            fg: Rgb::new(0xde, 0xde, 0xde),
            bg: Rgb::new(0x22, 0x22, 0x22),
            accent: Rgb::new(0xaa, 0x75, 0x9f),
            highlight: Rgb::new(0xff, 0xff, 0xff),
            fg_light: Rgb::new(0x78, 0x78, 0x78),
            tool_bg: Rgb::new(0x42, 0x49, 0x3c),
            user_bg: Rgb::new(0x42, 0x4b, 0x56),
            sys_bg: Rgb::new(0x4f, 0x41, 0x47),
            err_bg: Rgb::new(0x53, 0x3f, 0x3f),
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
        let parent = path
            .parent()
            .context("configuration path must have a parent directory")?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent).with_context(|| {
            format!("failed to create temporary config in {}", parent.display())
        })?;
        temporary
            .write_all(DEFAULT_CONFIG_TOML.as_bytes())
            .and_then(|()| temporary.as_file().sync_all())
            .with_context(|| format!("failed to write temporary config for {}", path.display()))?;
        temporary
            .persist(path)
            .map_err(|error| error.error)
            .with_context(|| format!("failed to replace config {}", path.display()))?;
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
                if let Err(error) = file
                    .write_all(DEFAULT_CONFIG_TOML.as_bytes())
                    .and_then(|()| file.sync_all())
                {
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
        match shell_words::split(&config.general.editor) {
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
        assert_eq!(config.general.editor, "emacs -nw");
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

        let custom = "[general]\neditor = \"custom-editor\"\n[theme]\naccent = \"#010203\"\n";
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
        std::fs::write(&path, "[general]\neditor = \"custom\"").unwrap();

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
        assert!(Config::from_toml("[general]\neditor = \"\"").is_err());
        assert!(Config::from_toml("[general]\neditor = \"'unclosed\"").is_err());
    }
}
