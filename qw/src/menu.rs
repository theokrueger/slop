//! Reusable completion menu for slash commands and `@` file mentions.
//!
//! The `@` detection and fuzzy file search follow pi's autocomplete model:
//! a token starting at a word boundary opens a file picker, paths are searched
//! with `fd`, and the selected path is inserted after the `@`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::commands::{self, SlashCommand};
use crate::providers::{self, ModelChoice, ModelVisibility};

const MAX_RESULTS: usize = 100;
const MAX_SUGGESTIONS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKind {
    Commands,
    Files,
    Models,
}

impl MenuKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Commands => "commands",
            Self::Files => "files",
            Self::Models => "models",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    Command(&'static SlashCommand),
    InsertFile {
        start: usize,
        value: String,
        append_space: bool,
        cursor_back: usize,
    },
    Model {
        provider: String,
        provider_name: String,
        id: String,
        name: String,
        context_window: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub label: String,
    pub description: String,
    pub action: MenuAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub kind: MenuKind,
    pub items: Vec<MenuItem>,
    selected: usize,
}

impl Menu {
    /// Build the menu that matches the prompt at `cursor`. File mentions win
    /// over slash commands, matching pi's autocomplete ordering.
    pub fn build(text: &str, cursor: usize, root: &Path) -> Option<Self> {
        if let Some(context) = file_context(text, cursor) {
            let items = file_items(root, &context);
            if items.is_empty() {
                return None;
            }
            return Some(Self {
                kind: MenuKind::Files,
                items,
                selected: 0,
            });
        }

        let items = commands::candidates(text)
            .into_iter()
            .map(|command| MenuItem {
                label: format!("/{}", command.name),
                description: command.description.to_owned(),
                action: MenuAction::Command(command),
            })
            .collect::<Vec<_>>();
        if items.is_empty() {
            return None;
        }
        Some(Self {
            kind: MenuKind::Commands,
            items,
            selected: 0,
        })
    }

    /// Build a model picker. `default` marks the configured default model.
    pub fn models(
        models: &[ModelChoice],
        query: &str,
        default: Option<(&str, &str)>,
    ) -> Option<Self> {
        Self::models_with_visibility(models, query, default, &ModelVisibility::default(), false)
    }

    pub fn models_with_visibility(
        models: &[ModelChoice],
        query: &str,
        default: Option<(&str, &str)>,
        visibility: &ModelVisibility,
        show_hidden: bool,
    ) -> Option<Self> {
        let tokens = query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect::<Vec<_>>();
        let items = models
            .iter()
            .filter(|model| {
                if visibility.unavailable_providers.contains(&model.provider) {
                    return false;
                }
                let hidden = visibility.model_hidden(&model.provider, &model.id);
                if !show_hidden && hidden {
                    return false;
                }
                let haystack = format!(
                    "{} {} {} {}",
                    model.name, model.id, model.provider, model.provider_name
                )
                .to_lowercase();
                tokens.iter().all(|token| haystack.contains(token))
            })
            .map(|model| {
                let is_default = default
                    .is_some_and(|(provider, id)| provider == model.provider && id == model.id);
                let key = providers::model_key(&model.provider, &model.id);
                let provider_hidden = visibility.hidden_providers.contains(&model.provider)
                    && !visibility.visible_models.contains(&key);
                let hidden = visibility.model_hidden(&model.provider, &model.id);
                let prefix = match (is_default, hidden) {
                    (true, true) => "* ! ",
                    (true, false) => "* ",
                    (false, true) => "! ",
                    (false, false) => "",
                };
                let label = format!("{prefix}{}", model.name);
                let mut details = vec![model.provider_name.clone(), model.id.clone()];
                if is_default {
                    details.push("default".to_owned());
                }
                if provider_hidden {
                    details.push("provider hidden".to_owned());
                } else if hidden {
                    details.push("hidden".to_owned());
                }
                let description = details.join(" | ");
                MenuItem {
                    label,
                    description,
                    action: MenuAction::Model {
                        provider: model.provider.clone(),
                        provider_name: model.provider_name.clone(),
                        id: model.id.clone(),
                        name: model.name.clone(),
                        context_window: model.context_window,
                    },
                }
            })
            .collect::<Vec<_>>();
        if items.is_empty() {
            return None;
        }
        Some(Self {
            kind: MenuKind::Models,
            items,
            selected: 0,
        })
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// Move the selection to `index`, clamped to the last remaining item.
    pub fn select_index(&mut self, index: usize) {
        self.selected = index.min(self.items.len().saturating_sub(1));
    }

    pub fn selected_item(&self) -> Option<&MenuItem> {
        self.items.get(self.selected)
    }

    pub fn select(&mut self, forward: bool) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if forward {
            (self.selected + 1) % self.items.len()
        } else {
            self.selected.checked_sub(1).unwrap_or(self.items.len() - 1)
        };
    }

    pub fn select_page(&mut self, forward: bool, page_size: usize) {
        let last = self.items.len().saturating_sub(1);
        self.selected = if forward {
            self.selected.saturating_add(page_size).min(last)
        } else {
            self.selected.saturating_sub(page_size)
        };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContext {
    pub start: usize,
    pub query: String,
    pub quoted: bool,
}

/// Find an active `@` token at `cursor`, allowing `@` anywhere in the prompt.
pub fn file_context(text: &str, cursor: usize) -> Option<FileContext> {
    let cursor = cursor.min(text.len());
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    let before = &text[line_start..cursor];

    if let Some(quote) = find_unclosed_quote(before) {
        if quote > 0 && before.as_bytes()[quote - 1] == b'@' && is_token_start(before, quote - 1) {
            return Some(FileContext {
                start: line_start + quote - 1,
                query: before[quote + 1..].to_owned(),
                quoted: true,
            });
        }
        return None;
    }

    let token_start = after_last_delimiter(before);
    let token = &before[token_start..];
    let stripped = strip_leading_wrappers(token);
    let at = token_start + (token.len() - stripped.len());
    let rest = stripped.strip_prefix('@')?;
    Some(FileContext {
        start: line_start + at,
        query: rest.to_owned(),
        quoted: false,
    })
}

fn find_unclosed_quote(text: &str) -> Option<usize> {
    let mut start = None;
    for (index, character) in text.char_indices() {
        if character == '"' {
            start = if start.is_some() { None } else { Some(index) };
        }
    }
    start
}

fn is_token_start(text: &str, at: usize) -> bool {
    let mut start = at;
    while start > 0 {
        let previous = text[..start].chars().next_back().expect("nonempty prefix");
        if !is_wrapper(previous) {
            break;
        }
        start -= previous.len_utf8();
    }
    match text[..start].chars().next_back() {
        None => true,
        Some(previous) => is_path_delimiter(previous) || is_separator(previous),
    }
}

fn after_last_delimiter(text: &str) -> usize {
    let mut start = 0;
    for (index, character) in text.char_indices() {
        if is_path_delimiter(character) || is_separator(character) {
            start = index + character.len_utf8();
        }
    }
    start
}

fn is_path_delimiter(character: char) -> bool {
    matches!(character, ' ' | '\t' | '"' | '\'' | '=')
}

fn is_separator(character: char) -> bool {
    character.is_whitespace() || is_cjk_punctuation(character)
}

fn is_cjk_punctuation(character: char) -> bool {
    matches!(
        character,
        '，' | '．'
            | '：'
            | '；'
            | '！'
            | '？'
            | '（'
            | '）'
            | '［'
            | '］'
            | '｛'
            | '｝'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '…'
            | '—'
    )
}

fn is_wrapper(character: char) -> bool {
    matches!(character, '(' | '[' | '{' | '<' | '`')
}

fn wrapper_closer(character: char) -> Option<char> {
    match character {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '<' => Some('>'),
        '`' => Some('`'),
        _ => None,
    }
}

fn strip_leading_wrappers(token: &str) -> &str {
    let mut result = token;
    while let Some(first) = result.chars().next() {
        let Some(closer) = wrapper_closer(first) else {
            break;
        };
        if result[first.len_utf8()..].contains(closer) {
            break;
        }
        result = &result[first.len_utf8()..];
    }
    result
}

#[derive(Debug, Clone)]
struct FileEntry {
    path: String,
    is_dir: bool,
}

struct SearchScope {
    base: PathBuf,
    query: String,
    display_base: String,
}

fn file_items(root: &Path, context: &FileContext) -> Vec<MenuItem> {
    let scope = resolve_scope(root, &context.query);
    let entries = search(&scope.base, &scope.query);
    let mut scored = entries
        .into_iter()
        .map(|entry| {
            let score = score_entry(&entry.path, &scope.query, entry.is_dir);
            (entry, score)
        })
        .filter(|(_, score)| *score > 0)
        .collect::<Vec<_>>();
    scored.sort_by(|(left, left_score), (right, right_score)| {
        right_score
            .cmp(left_score)
            .then_with(|| depth(&left.path).cmp(&depth(&right.path)))
            .then_with(|| left.path.len().cmp(&right.path.len()))
            .then_with(|| left.path.cmp(&right.path))
    });
    scored.truncate(MAX_SUGGESTIONS);
    scored
        .into_iter()
        .map(|(entry, _)| file_item(&scope, &entry, context))
        .collect()
}

fn resolve_scope(root: &Path, query: &str) -> SearchScope {
    let normalized = query.replace('\\', "/");
    let Some(slash) = normalized.rfind('/') else {
        return SearchScope {
            base: root.to_owned(),
            query: normalized,
            display_base: String::new(),
        };
    };

    let display_base = normalized[..=slash].to_owned();
    let query = normalized[slash + 1..].to_owned();
    let base = if let Some(home) = display_base.strip_prefix("~/") {
        home_path().join(home)
    } else if display_base.starts_with('/') {
        PathBuf::from(&display_base)
    } else {
        root.join(&display_base)
    };
    SearchScope {
        base,
        query,
        display_base,
    }
}

fn home_path() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("~"), PathBuf::from)
}

fn file_item(scope: &SearchScope, entry: &FileEntry, context: &FileContext) -> MenuItem {
    let display = format!("{}{}", scope.display_base, entry.path);
    let completion = if entry.is_dir {
        format!("{display}/")
    } else {
        display.clone()
    };
    let needs_quotes = context.quoted
        || completion
            .chars()
            .any(|character| character.is_whitespace() || is_cjk_punctuation(character));
    let value = if needs_quotes {
        format!("@\"{completion}\"")
    } else {
        format!("@{completion}")
    };
    let name = entry
        .path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(&entry.path);
    let label = if entry.is_dir {
        format!("{name}/")
    } else {
        name.to_owned()
    };
    MenuItem {
        label,
        description: display,
        action: MenuAction::InsertFile {
            start: context.start,
            value,
            append_space: !entry.is_dir,
            cursor_back: usize::from(entry.is_dir && needs_quotes),
        },
    }
}

fn depth(path: &str) -> usize {
    path.split('/').filter(|part| !part.is_empty()).count()
}

fn score_entry(path: &str, query: &str, is_dir: bool) -> i32 {
    let name = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path);
    let lower_name = name.to_lowercase();
    let lower_query = query.to_lowercase();
    let lower_path = path.to_lowercase();
    let mut score = if lower_query.is_empty() {
        1
    } else if lower_name == lower_query {
        100
    } else if lower_name.starts_with(&lower_query) {
        80
    } else if lower_name.contains(&lower_query) {
        50
    } else if lower_path.contains(&lower_query) {
        30
    } else {
        0
    };
    if is_dir && score > 0 {
        score += 10;
    }
    score
}

fn search(base: &Path, query: &str) -> Vec<FileEntry> {
    if !base.is_dir() {
        return Vec::new();
    }
    search_with_fd(base, query).unwrap_or_else(|| walk(base))
}

fn search_with_fd(base: &Path, query: &str) -> Option<Vec<FileEntry>> {
    let mut command = Command::new("fd");
    command
        .arg("--base-directory")
        .arg(base)
        .arg("--max-results")
        .arg(MAX_RESULTS.to_string())
        .arg("--type")
        .arg("f")
        .arg("--type")
        .arg("d")
        .arg("--follow")
        .arg("--hidden")
        .arg("--exclude")
        .arg(".git")
        .arg("--exclude")
        .arg(".git/*")
        .arg("--exclude")
        .arg(".git/**");
    if query.contains('/') {
        command.arg("--full-path");
    }
    if !query.is_empty() {
        command.arg("--").arg(fd_query(query));
    }

    let output = command.output().ok()?;
    if !output.status.success() {
        return Some(Vec::new());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(
        stdout
            .lines()
            .filter(|line| !line.is_empty())
            .filter_map(|line| {
                let line = line.replace('\\', "/");
                let line = line.strip_prefix("./").unwrap_or(&line);
                if line == ".git" || line.starts_with(".git/") || line.contains("/.git/") {
                    return None;
                }
                let is_dir = line.ends_with('/');
                Some(FileEntry {
                    path: line.trim_end_matches('/').to_owned(),
                    is_dir,
                })
            })
            .collect(),
    )
}

fn fd_query(query: &str) -> String {
    let normalized = query.replace('\\', "/");
    if !normalized.contains('/') {
        return escape_regex(&normalized);
    }
    let trailing = normalized.ends_with('/');
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return normalized;
    }
    let mut pattern = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(escape_regex)
        .collect::<Vec<_>>()
        .join("[\\\\/]");
    if trailing {
        pattern.push_str("[\\\\/]");
    }
    pattern
}

fn escape_regex(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(
            character,
            '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn walk(base: &Path) -> Vec<FileEntry> {
    fn visit(base: &Path, directory: &Path, entries: &mut Vec<FileEntry>) {
        let Ok(read) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in read.flatten() {
            if entries.len() >= MAX_RESULTS {
                return;
            }
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let path = entry.path();
            let Ok(relative) = path.strip_prefix(base) else {
                continue;
            };
            let display = relative.to_string_lossy().replace('\\', "/");
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            entries.push(FileEntry {
                path: display,
                is_dir,
            });
            if is_dir {
                visit(base, &path, entries);
            }
        }
    }

    let mut entries = Vec::new();
    visit(base, base, &mut entries);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn at_prefix_works_anywhere_in_the_prompt() {
        let context =
            file_context("please look at @src/ma", "please look at @src/ma".len()).unwrap();
        assert_eq!(context.query, "src/ma");
        assert!(!context.quoted);

        let context = file_context("look (@src", "look (@src".len()).unwrap();
        assert_eq!(context.query, "src");

        let context = file_context("look @\"my dir/fi", "look @\"my dir/fi".len()).unwrap();
        assert_eq!(context.query, "my dir/fi");
        assert!(context.quoted);
    }

    #[test]
    fn at_prefix_ignores_emails_and_plain_words() {
        assert!(file_context("me@host.com", "me@host.com".len()).is_none());
        assert!(file_context("@", 0).is_none());
        assert!(file_context("plain text", "plain text".len()).is_none());
    }

    #[test]
    fn builds_scoped_file_suggestions_and_completion_values() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("src")).unwrap();
        std::fs::write(directory.path().join("src/main.rs"), "").unwrap();
        std::fs::write(directory.path().join("src/lib.rs"), "").unwrap();
        std::fs::write(directory.path().join("README.md"), "").unwrap();

        let text = "look at @src/";
        let menu = Menu::build(text, text.len(), directory.path()).unwrap();
        assert_eq!(menu.kind, MenuKind::Files);
        assert!(menu.items.iter().any(|item| item.label == "main.rs"));
        let main = menu
            .items
            .iter()
            .find(|item| item.label == "main.rs")
            .unwrap();
        assert_eq!(main.description, "src/main.rs");
        assert!(matches!(
            &main.action,
            MenuAction::InsertFile { value, append_space: true, .. } if value == "@src/main.rs"
        ));
    }

    #[test]
    fn quoted_paths_are_completed_with_quotes() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("my dir")).unwrap();
        std::fs::write(directory.path().join("my dir/a.rs"), "").unwrap();

        let text = "look at @\"my dir/";
        let menu = Menu::build(text, text.len(), directory.path()).unwrap();
        let item = menu.items.iter().find(|item| item.label == "a.rs").unwrap();
        assert!(matches!(
            &item.action,
            MenuAction::InsertFile { value, .. } if value == "@\"my dir/a.rs\""
        ));
    }

    #[test]
    fn model_menu_filters_and_marks_the_default() {
        let models = vec![
            ModelChoice {
                provider: "opencode-go".into(),
                provider_name: "OpenCode Go".into(),
                id: "kimi-k3".into(),
                name: "Kimi K3".into(),
                context_window: Some(256_000),
                max_tokens: None,
                input_cost: 0.0,
                output_cost: 0.0,
                cache_read_cost: 0.0,
                cache_write_cost: 0.0,
                thinking_levels: Vec::new(),
                default_thinking_level: String::new(),
                apis: BTreeMap::new(),
            },
            ModelChoice {
                provider: "opencode-go".into(),
                provider_name: "OpenCode Go".into(),
                id: "deepseek-v4.1-flash".into(),
                name: "DeepSeek V4.1 Flash".into(),
                context_window: Some(1_000_000),
                max_tokens: None,
                input_cost: 0.0,
                output_cost: 0.0,
                cache_read_cost: 0.0,
                cache_write_cost: 0.0,
                thinking_levels: Vec::new(),
                default_thinking_level: String::new(),
                apis: BTreeMap::new(),
            },
        ];
        let menu = Menu::models(&models, "deep", Some(("opencode-go", "kimi-k3"))).unwrap();
        assert_eq!(menu.kind, MenuKind::Models);
        assert_eq!(menu.items.len(), 1);
        assert_eq!(menu.items[0].label, "DeepSeek V4.1 Flash");

        let all = Menu::models(&models, "", Some(("opencode-go", "kimi-k3"))).unwrap();
        assert!(all.items.iter().any(|item| item.label == "* Kimi K3"));
    }

    #[test]
    fn page_selection_moves_five_items_and_clamps_to_ends() {
        let mut menu = Menu::build("/", 1, Path::new(".")).unwrap();
        assert!(menu.items.len() > 5);
        menu.select_page(true, 5);
        assert_eq!(menu.selected_index(), 5);
        menu.select_page(true, 100);
        assert_eq!(menu.selected_index(), menu.items.len() - 1);
        menu.select_page(false, 5);
        assert_eq!(menu.selected_index(), menu.items.len() - 6);
        menu.select_page(false, 100);
        assert_eq!(menu.selected_index(), 0);
    }

    #[test]
    fn command_menu_is_used_when_no_file_context_is_active() {
        let menu = Menu::build("/tr", 3, Path::new(".")).unwrap();
        assert_eq!(menu.kind, MenuKind::Commands);
        assert_eq!(menu.items[0].label, "/tree");
    }
}
