use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, Table, Value};

use crate::theme::Rgb;

pub const DEFAULT_CONFIG_TOML: &str = include_str!("../qw.toml");

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub general: GeneralConfig,
    pub theme: ThemeConfig,
    pub syntax: SyntaxConfig,
    pub model: ModelConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    /// Command used by Ctrl+F. Arguments are shell-style quoted, not evaluated.
    pub editor: String,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            editor: "emacs -nw".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelConfig {
    pub provider: String,
    pub id: String,
}

impl ModelConfig {
    pub fn reference(&self) -> Option<(&str, &str)> {
        (!self.provider.is_empty() && !self.id.is_empty())
            .then_some((self.provider.as_str(), self.id.as_str()))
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
        Self::replace_config(path, DEFAULT_CONFIG_TOML)?;
        Ok(status)
    }

    /// Persist the default model while preserving the rest of the config.
    pub fn set_default_model(provider: &str, id: &str) -> anyhow::Result<PathBuf> {
        let path =
            Self::default_path().context("could not determine the default configuration path")?;
        Self::set_default_model_at(&path, provider, id)?;
        Ok(path)
    }

    pub(crate) fn set_default_model_at(
        path: &Path,
        provider: &str,
        id: &str,
    ) -> anyhow::Result<()> {
        let (path, text) = match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                // Rename the resolved target, not the link itself. If the link
                // is dangling or cyclic, fail rather than replacing it.
                let path = if metadata.is_symlink() {
                    path.canonicalize().with_context(|| {
                        format!("failed to resolve config symlink {}", path.display())
                    })?
                } else {
                    path.to_owned()
                };
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("failed to read config {}", path.display()))?;
                Self::from_toml(&text)
                    .with_context(|| format!("failed to load config {}", path.display()))?;
                (path, text)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                (path.to_owned(), DEFAULT_CONFIG_TOML.to_owned())
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect config {}", path.display()));
            }
        };

        let mut document: DocumentMut = text
            .parse()
            .with_context(|| format!("failed to parse config {} for editing", path.display()))?;
        let model = document
            .entry("model")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut()
            .context("model config must be a table")?;
        for (key, setting) in [("provider", provider), ("id", id)] {
            let mut value = Value::from(setting);
            if let Some(existing) = model.get_mut(key).and_then(Item::as_value_mut) {
                *value.decor_mut() = existing.decor().clone();
                *existing = value;
            } else {
                model.insert(key, Item::Value(value));
            }
        }

        let mut updated = document.to_string();
        if !text.ends_with('\n') && updated.ends_with('\n') {
            updated.pop();
        }
        // toml_edit emits LF. Keep CRLF when the source uses it consistently.
        if text.contains("\r\n")
            && !text
                .split_terminator("\r\n")
                .any(|line| line.contains('\n'))
        {
            updated = updated.replace('\n', "\r\n");
        }
        Self::replace_config(&path, &updated)
    }

    fn replace_config(path: &Path, text: &str) -> anyhow::Result<()> {
        let parent = path
            .parent()
            .context("configuration path must have a parent directory")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent).with_context(|| {
            format!("failed to create temporary config in {}", parent.display())
        })?;
        temporary
            .write_all(text.as_bytes())
            .and_then(|()| temporary.as_file().sync_all())
            .with_context(|| format!("failed to write temporary config for {}", path.display()))?;
        temporary
            .persist(path)
            .map_err(|error| error.error)
            .with_context(|| format!("failed to replace config {}", path.display()))?;
        Ok(())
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
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                Ok(InitConfigStatus::AlreadyExists)
            }
            Err(error) => Err(error)
                .with_context(|| format!("failed to create default config {}", path.display())),
        }
    }

    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text).context("invalid TOML")?;
        match shell_words::split(&config.general.editor) {
            Ok(parts) if parts.first().is_some_and(|name| !name.trim().is_empty()) => Ok(config),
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
    fn default_model_is_persisted_without_losing_other_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qw.toml");
        let original = concat!(
            "# preferences\n[general]\n  editor  = 'custom' # my editor\n\n",
            "[ model ] # default model\n  'provider'  = 'old-provider' # preferred provider\n",
            "  id='old-model' # preferred model\n\n",
            "[theme]\naccent = '#010203'\n\n# end",
        );
        std::fs::write(&path, original).unwrap();

        Config::set_default_model_at(&path, "opencode-go", "kimi-k3").unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved,
            original
                .replace("'old-provider'", "\"opencode-go\"")
                .replace("'old-model'", "\"kimi-k3\"")
        );
        let config = Config::from_toml(&saved).unwrap();
        assert_eq!(config.general.editor, "custom");
        assert_eq!(config.theme.accent, Rgb::new(1, 2, 3));
        assert_eq!(config.model.reference(), Some(("opencode-go", "kimi-k3")));
    }

    #[test]
    fn saving_default_model_adds_a_missing_model_table() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qw.toml");
        let original = "# preferences\r\n[general]\r\neditor='custom' # my editor\r\n";
        std::fs::write(&path, original).unwrap();

        Config::set_default_model_at(&path, "provider", "model").unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved,
            format!("{original}\r\n[model]\r\nprovider = \"provider\"\r\nid = \"model\"\r\n")
        );
        let config = Config::from_toml(&saved).unwrap();
        assert_eq!(config.model.reference(), Some(("provider", "model")));
    }

    #[test]
    fn saving_default_model_handles_inline_and_dotted_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qw.toml");

        for original in ["model={ id='old' } # inline", "model.id='old' # dotted"] {
            std::fs::write(&path, original).unwrap();
            Config::set_default_model_at(&path, "provider", "a\"b\\c").unwrap();
            let saved = std::fs::read_to_string(&path).unwrap();
            let config = Config::from_toml(&saved).unwrap();
            assert_eq!(config.model.reference(), Some(("provider", "a\"b\\c")));
            let comment = original.split_once('#').unwrap().1;
            assert!(saved.contains(&format!("#{comment}")));
            assert!(!saved.ends_with('\n'));
        }
    }

    #[test]
    fn saving_default_model_creates_a_missing_config_from_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("qw.toml");

        Config::set_default_model_at(&path, "provider", "model").unwrap();
        let config = Config::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            config,
            Config {
                model: ModelConfig {
                    provider: "provider".to_owned(),
                    id: "model".to_owned(),
                },
                ..Config::default()
            }
        );
    }

    #[test]
    fn saving_default_model_does_not_replace_invalid_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qw.toml");
        let original = "[general]\neditor = ''\n";
        std::fs::write(&path, original).unwrap();

        assert!(Config::set_default_model_at(&path, "provider", "model").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn saving_default_model_through_a_symlink_atomically_replaces_target() {
        use std::io::Read;
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qw.toml");
        let relative_target = Path::new("other/config.toml");
        let target = directory.path().join(relative_target);
        std::fs::create_dir(target.parent().unwrap()).unwrap();
        let original = "# preferences\n[model]\nprovider = 'old'\nid = 'old'\n";
        std::fs::write(&target, original).unwrap();
        symlink(relative_target, &path).unwrap();
        let mut open_target = std::fs::File::open(&target).unwrap();

        Config::set_default_model_at(&path, "provider", "model").unwrap();

        assert_eq!(std::fs::read_link(&path).unwrap(), relative_target);
        let saved = std::fs::read_to_string(&target).unwrap();
        assert!(saved.starts_with("# preferences\n"));
        let config = Config::from_toml(&saved).unwrap();
        assert_eq!(config.model.reference(), Some(("provider", "model")));
        let mut old_text = String::new();
        open_target.read_to_string(&mut old_text).unwrap();
        assert_eq!(old_text, original);
    }

    #[cfg(unix)]
    #[test]
    fn saving_default_model_does_not_replace_a_dangling_symlink() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("qw.toml");
        let missing = Path::new("missing.toml");
        symlink(missing, &path).unwrap();

        assert!(Config::set_default_model_at(&path, "provider", "model").is_err());
        assert_eq!(std::fs::read_link(&path).unwrap(), missing);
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
