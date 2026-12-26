use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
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
    pub syntax: SyntaxConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    /// Command used by Ctrl+F. Arguments are shell-style quoted, not evaluated.
    pub editor: String,
    /// Maximum number of subagents running concurrently; the root does not count.
    #[serde(
        alias = "max_agents",
        alias = "max_running_agents",
        alias = "max_running_subagents",
        alias = "max_concurrent_subagents"
    )]
    pub max_subagents: usize,
    /// Maximum number of background shell processes running concurrently.
    #[serde(
        alias = "max_processes",
        alias = "max_running_processes",
        alias = "max_background_processes",
        alias = "max_concurrent_processes"
    )]
    pub max_async_processes: usize,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            editor: "emacs -nw".to_owned(),
            max_subagents: 5,
            max_async_processes: 16,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    pub fg: Rgb,
    pub bg: Rgb,
    pub accent: Rgb,
    pub cursor: Rgb,
    pub highlight: Rgb,
    pub fg_light: Rgb,
    pub tool_bg: Rgb,
    pub tool_pending_bg: Rgb,
    pub tool_running_bg: Rgb,
    pub user_bg: Rgb,
    pub sys_bg: Rgb,
    pub err_bg: Rgb,
    pub status_bg: Rgb,
    pub status_highlight: Rgb,
    pub menu_selection: Rgb,
    pub menu_command: Rgb,
    pub line_highlight: Rgb,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            fg: Rgb::new(0x00, 0x00, 0x00),
            bg: Rgb::new(0xad, 0xd8, 0xe6),
            accent: Rgb::new(0x00, 0x00, 0xcd),
            cursor: Rgb::new(0xff, 0x00, 0x00),
            highlight: Rgb::new(0x66, 0xcd, 0xaa),
            fg_light: Rgb::new(0x5f, 0x6b, 0x70),
            tool_bg: Rgb::new(0xb1, 0xe2, 0xb1),
            tool_pending_bg: Rgb::new(0xff, 0xd9, 0xa0),
            tool_running_bg: Rgb::new(0xff, 0xef, 0x00),
            user_bg: Rgb::new(0xc0, 0xc0, 0xc0),
            sys_bg: Rgb::new(0xce, 0xaf, 0xce),
            err_bg: Rgb::new(0xed, 0xc8, 0xce),
            status_bg: Rgb::new(0xee, 0xe8, 0xaa),
            status_highlight: Rgb::new(0xff, 0x00, 0x00),
            menu_selection: Rgb::new(0xb5, 0xff, 0xd1),
            menu_command: Rgb::new(0xb3, 0x5c, 0xaf),
            line_highlight: Rgb::new(0x00, 0xff, 0xff),
        }
    }
}

/// Syntax-highlighting colors. `default` applies to every language and each
/// `[syntax.languages.<name>]` table overrides only the fields it sets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyntaxConfig {
    pub default: SyntaxColors,
    pub languages: BTreeMap<String, SyntaxOverride>,
}

impl SyntaxConfig {
    /// Resolve the palette for the first matching language name, falling back
    /// to the default palette. Matching is case-insensitive.
    pub fn colors_for<'a>(&self, candidates: impl IntoIterator<Item = &'a str>) -> SyntaxColors {
        let mut is_rust = false;
        let mut overrides = None;
        for candidate in candidates {
            is_rust |= candidate.eq_ignore_ascii_case("rust");
            if overrides.is_none()
                && let Some((_, language)) = self
                    .languages
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(candidate))
            {
                overrides = Some(language);
            }
        }

        let mut colors = match overrides {
            Some(overrides) => overrides.apply(&self.default),
            None => self.default.clone(),
        };
        // Rust's TextMate grammar scopes `let` and primitive types as
        // `storage.type`, while Emacs treats `let` as a keyword. An explicit
        // `storage` override still wins.
        if is_rust && overrides.is_none_or(|overrides| overrides.storage.is_none()) {
            colors.storage = colors.keyword;
        }
        colors
    }
}

/// A complete palette, with values drawn from Emacs' light theme defaults and
/// the user's `lightblue` GUI theme overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyntaxColors {
    pub comment: Rgb,
    pub keyword: Rgb,
    pub string: Rgb,
    pub number: Rgb,
    pub constant: Rgb,
    pub function: Rgb,
    pub builtin: Rgb,
    #[serde(rename = "type")]
    pub type_name: Rgb,
    pub storage: Rgb,
    pub variable: Rgb,
    pub operator: Rgb,
    pub preprocessor: Rgb,
    pub tag: Rgb,
    pub attribute: Rgb,
    pub punctuation: Rgb,
    pub invalid: Rgb,
}

impl Default for SyntaxColors {
    fn default() -> Self {
        Self {
            comment: Rgb::new(0xb2, 0x22, 0x22),
            keyword: Rgb::new(0x00, 0x00, 0xcd),
            string: Rgb::new(0x8b, 0x00, 0x8b),
            number: Rgb::new(0x00, 0x6e, 0x6e),
            constant: Rgb::new(0x00, 0x6e, 0x6e),
            function: Rgb::new(0xff, 0x00, 0x00),
            builtin: Rgb::new(0xb3, 0x5c, 0xaf),
            type_name: Rgb::new(0x22, 0x8b, 0x22),
            storage: Rgb::new(0x22, 0x8b, 0x22),
            variable: Rgb::new(0xa0, 0x52, 0x2d),
            operator: Rgb::new(0x00, 0x00, 0xcd),
            preprocessor: Rgb::new(0xb3, 0x5c, 0xaf),
            tag: Rgb::new(0x00, 0x00, 0xcd),
            attribute: Rgb::new(0xa0, 0x52, 0x2d),
            punctuation: Rgb::new(0x00, 0x00, 0x00),
            invalid: Rgb::new(0xff, 0x45, 0x00),
        }
    }
}

/// Optional per-language overrides; unset fields inherit `[syntax.default]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyntaxOverride {
    pub comment: Option<Rgb>,
    pub keyword: Option<Rgb>,
    pub string: Option<Rgb>,
    pub number: Option<Rgb>,
    pub constant: Option<Rgb>,
    pub function: Option<Rgb>,
    pub builtin: Option<Rgb>,
    #[serde(rename = "type")]
    pub type_name: Option<Rgb>,
    pub storage: Option<Rgb>,
    pub variable: Option<Rgb>,
    pub operator: Option<Rgb>,
    pub preprocessor: Option<Rgb>,
    pub tag: Option<Rgb>,
    pub attribute: Option<Rgb>,
    pub punctuation: Option<Rgb>,
    pub invalid: Option<Rgb>,
}

impl SyntaxOverride {
    fn apply(&self, base: &SyntaxColors) -> SyntaxColors {
        let mut colors = base.clone();
        macro_rules! apply {
            ($($field:ident),+ $(,)?) => {
                $(if let Some(color) = self.$field { colors.$field = color; })+
            };
        }
        apply!(
            comment,
            keyword,
            string,
            number,
            constant,
            function,
            builtin,
            type_name,
            storage,
            variable,
            operator,
            preprocessor,
            tag,
            attribute,
            punctuation,
            invalid,
        );
        colors
    }
}

impl Config {
    /// Load `~/.config/qw/config.toml`, creating it from the bundled defaults
    /// when it does not exist. Existing configuration is never overwritten.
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
        Self::stage_defaults(path)?
            .persist(path)
            .map_err(|error| error.error)
            .with_context(|| format!("failed to replace config {}", path.display()))?;
        Ok(status)
    }

    fn stage_defaults(path: &Path) -> anyhow::Result<tempfile::NamedTempFile> {
        let parent = path
            .parent()
            .context("configuration path must have a parent directory")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent).with_context(|| {
            format!("failed to create temporary config in {}", parent.display())
        })?;
        temporary
            .write_all(DEFAULT_CONFIG_TOML.as_bytes())
            .and_then(|()| temporary.as_file().sync_all())
            .with_context(|| format!("failed to write temporary config for {}", path.display()))?;
        Ok(temporary)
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
        // Publish only complete files. A concurrent first launch must see
        // either the entire default config or the winning user's file.
        match Self::stage_defaults(path)?.persist_noclobber(path) {
            Ok(_) => Ok(InitConfigStatus::Created),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                Ok(InitConfigStatus::AlreadyExists)
            }
            Err(error) => Err(error.error)
                .with_context(|| format!("failed to create default config {}", path.display())),
        }
    }

    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text).context("invalid TOML")?;
        // Palette lookup ignores ASCII case. Do not let map ordering
        // silently shadow one of two conflicting language sections.
        let mut languages = std::collections::HashSet::new();
        for name in config.syntax.languages.keys() {
            anyhow::ensure!(
                languages.insert(name.to_ascii_lowercase()),
                "duplicate syntax language (case-insensitive): {name}"
            );
        }
        match shell_words::split(&config.general.editor) {
            Ok(parts) if parts.first().is_some_and(|name| !name.trim().is_empty()) => {}
            Ok(_) => anyhow::bail!("editor must not be empty"),
            Err(error) => anyhow::bail!("invalid editor command: {error}"),
        }
        anyhow::ensure!(
            config.general.max_subagents > 0,
            "max_subagents must be at least 1"
        );
        anyhow::ensure!(
            config.general.max_async_processes > 0,
            "max_async_processes must be at least 1"
        );
        Ok(config)
    }

    pub fn default_path() -> Option<PathBuf> {
        Self::default_dir().map(|dir| dir.join("config.toml"))
    }

    /// Directory holding qw's user configuration files (`~/.config/qw`).
    pub fn default_dir() -> Option<PathBuf> {
        directories::BaseDirs::new()
            .map(|directories| directories.home_dir().join(".config").join("qw"))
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
        assert_eq!(config.general.max_subagents, 5);
        assert_eq!(config.general.max_async_processes, 16);
    }

    #[test]
    fn concurrency_limits_are_configurable() {
        let config =
            Config::from_toml("[general]\nmax_subagents = 2\nmax_async_processes = 8\n").unwrap();
        assert_eq!(config.general.max_subagents, 2);
        assert_eq!(config.general.max_async_processes, 8);

        assert!(Config::from_toml("[general]\nmax_subagents = 0\n").is_err());
        assert!(Config::from_toml("[general]\nmax_async_processes = 0\n").is_err());
    }

    #[test]
    fn first_load_creates_defaults_and_never_overwrites_existing_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .join("nested")
            .join("qw")
            .join("config.toml");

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
    fn concurrent_initialization_publishes_one_complete_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        let status = Config::ensure_default_file(&path).unwrap();
                        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG_TOML);
                        status
                    })
                })
                .collect();
            assert_eq!(
                workers
                    .into_iter()
                    .map(|worker| worker.join().unwrap())
                    .filter(|status| *status == InitConfigStatus::Created)
                    .count(),
                1
            );
        });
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
    fn syntax_overrides_merge_with_defaults_case_insensitively() {
        let config = Config::from_toml(
            "[syntax.default]\nkeyword = \"#010203\"\n[syntax.languages.rust]\nstring = \"#040506\"\n",
        )
        .unwrap();
        let defaults = SyntaxColors::default();
        assert_eq!(config.syntax.default.keyword, Rgb::new(1, 2, 3));

        let rust = config.syntax.colors_for(["RUST"]);
        assert_eq!(rust.keyword, Rgb::new(1, 2, 3));
        assert_eq!(rust.string, Rgb::new(4, 5, 6));
        assert_eq!(rust.function, defaults.function);
        // Rust maps storage types to the keyword color unless overridden.
        assert_eq!(rust.storage, Rgb::new(1, 2, 3));

        let python = config.syntax.colors_for(["python"]);
        assert_eq!(python.string, defaults.string);
        assert_eq!(python.storage, defaults.storage);
    }

    #[test]
    fn case_insensitive_language_collisions_are_rejected() {
        let error =
            Config::from_toml("[syntax.languages.rust]\n[syntax.languages.Rust]\n").unwrap_err();
        assert!(error.to_string().contains("duplicate syntax language"));
    }

    #[test]
    fn invalid_colors_and_unknown_fields_are_errors() {
        assert!(Config::from_toml("[theme]\nfg = \"red\"\n").is_err());
        assert!(Config::from_toml("[theme]\nunknown = true\n").is_err());
        assert!(Config::from_toml("[syntax.default]\nunknown = \"#000000\"\n").is_err());
        assert!(Config::from_toml("[syntax.languages.rust]\nunknown = \"#000000\"\n").is_err());
        assert!(Config::from_toml("[general]\neditor = \"'' -nw\"").is_err());
        assert!(Config::from_toml("[general]\neditor = \"\"").is_err());
        assert!(Config::from_toml("[general]\neditor = \"'unclosed\"").is_err());
    }
}
