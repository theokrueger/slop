//! Server-rendered TUI: all presentation state lives here, and clients receive
//! terminal escape sequences generated from the rendered buffer.

mod help;
pub mod input;
mod render;

use std::path::PathBuf;

use ratatui::buffer::Buffer;

use uuid::Uuid;

use crate::memory::DocSummary;
use crate::memory::ops::ArchivedSummary;
use crate::session::{ProjectId, ProjectSummary, layout::Direction};

pub use input::Action;
pub use input::handle_key;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Projects,
    Memory,
    Help,
    Prompt,
    Integrations,
}

impl Mode {
    /// Whether this screen replaces the panes rather than showing them.
    pub fn is_fullscreen(self) -> bool {
        matches!(
            self,
            Mode::Projects | Mode::Memory | Mode::Help | Mode::Prompt | Mode::Integrations
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneRequest {
    NewProject { cwd: PathBuf },
    Split(Direction),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePicker {
    pub selected: usize,
    pub request: PaneRequest,
}

#[derive(Debug, Clone, Default)]
pub struct ProjectSwitcher {
    pub selected: usize,
    pub archived: bool,
    pub archived_items: Vec<ArchivedProjectItem>,
    pub filter: String,
    pub filter_editing: bool,
    pub pending: Option<Pending>,
}

#[derive(Debug, Clone)]
pub struct ArchivedProjectItem {
    pub id: Uuid,
    pub name: String,
    pub cwd: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Pending {
    pub action: PendingAction,
    pub label: String,
}

#[derive(Debug, Clone)]
pub enum PendingAction {
    ArchiveProject(ProjectId),
    RestoreProject(Uuid),
    DeleteProject(Uuid),
    ArchiveMemory(String),
    RestoreMemory(String),
    DeleteMemory(String),
}

#[derive(Debug, Clone, Default)]
pub struct MemoryPanel {
    pub selected: usize,
    pub scroll: u16,
    pub docs: Vec<DocSummary>,
    pub archived_docs: Vec<ArchivedSummary>,
    pub archived: bool,
    pub filter: String,
    pub filter_editing: bool,
    pub pending: Option<Pending>,
    pub preview: Option<String>,
    pub preview_slug: Option<String>,
    pub preview_title: String,
    pub warning: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    NewProject,
    NewMemory,
    RenameProject,
    RenameMemory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptTarget {
    Project(ProjectId),
    Memory(String),
}

#[derive(Debug, Clone)]
pub struct Prompt {
    pub kind: PromptKind,
    pub target: Option<PromptTarget>,
    pub label: String,
    pub value: Vec<char>,
    pub cursor: usize,
}

impl Prompt {
    pub fn new(kind: PromptKind, label: impl Into<String>, value: impl Into<String>) -> Self {
        let value: Vec<char> = value.into().chars().collect();
        let cursor = value.len();
        Self {
            kind,
            target: None,
            label: label.into(),
            value,
            cursor,
        }
    }

    pub fn rename(
        kind: PromptKind,
        target: PromptTarget,
        label: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        let mut prompt = Self::new(kind, label, value);
        prompt.target = Some(target);
        prompt
    }

    pub fn text(&self) -> String {
        self.value.iter().collect()
    }

    pub fn insert(&mut self, ch: char) {
        if self.cursor <= self.value.len() {
            self.value.insert(self.cursor, ch);
            self.cursor += 1;
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.value.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.value.len() {
            self.value.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        if self.cursor < self.value.len() {
            self.cursor += 1;
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.value.len();
    }
}

#[derive(Debug, Clone)]
pub struct UiState {
    pub mode: Mode,
    pub switcher: ProjectSwitcher,
    pub memory: MemoryPanel,
    pub prompt: Option<Prompt>,
    pub pane_picker: Option<PanePicker>,
    pub help_scroll: u16,
    pub stack: Vec<Mode>,
    pub prefix: bool,
    pub default_project_dir: PathBuf,
    pub status: Option<String>,
    pub status_sticky: bool,
}

impl UiState {
    pub fn new(default_project_dir: PathBuf) -> Self {
        Self {
            mode: Mode::Normal,
            switcher: ProjectSwitcher::default(),
            memory: MemoryPanel::default(),
            prompt: None,
            pane_picker: None,
            help_scroll: 0,
            stack: vec![Mode::Normal],
            prefix: false,
            default_project_dir,
            status: None,
            status_sticky: false,
        }
    }

    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
        self.status_sticky = false;
    }

    pub fn set_error(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
        self.status_sticky = true;
    }

    pub fn clear_status(&mut self) {
        if !self.status_sticky {
            self.status = None;
        }
    }

    pub fn start_screen(&mut self, screen: Mode) {
        self.stack = vec![screen];
        self.mode = screen;
        self.prefix = false;
        self.prompt = None;
        self.pane_picker = None;
        self.help_scroll = 0;
    }

    pub fn push_screen(&mut self, screen: Mode) {
        if self.mode == screen {
            return;
        }
        if self.mode == Mode::Integrations {
            self.pane_picker = None;
        }
        self.stack.push(screen);
        self.mode = screen;
        self.prefix = false;
    }

    pub fn pop_screen(&mut self) {
        match self.mode {
            Mode::Projects => {
                self.switcher.filter_editing = false;
                self.switcher.pending = None;
            }
            Mode::Memory => {
                self.memory.filter_editing = false;
                self.memory.pending = None;
            }
            Mode::Help => self.help_scroll = 0,
            Mode::Prompt => self.prompt = None,
            Mode::Integrations => self.pane_picker = None,
            Mode::Normal => {}
        }
        self.prefix = false;
        if self.stack.len() > 1 {
            self.stack.pop();
        }
        self.mode = *self.stack.last().unwrap_or(&Mode::Normal);
    }

    /// Selecting a project always starts a brand-new screen stack.
    pub fn reset_to_project(&mut self) {
        self.stack = vec![Mode::Normal];
        self.mode = Mode::Normal;
        self.prefix = false;
        self.prompt = None;
        self.pane_picker = None;
        self.help_scroll = 0;
        self.switcher.filter_editing = false;
        self.switcher.pending = None;
        self.memory.filter_editing = false;
        self.memory.pending = None;
    }

    pub fn start_projects(&mut self, active_index: Option<usize>, count: usize) {
        self.switcher = project_switcher(active_index, count);
        self.start_screen(Mode::Projects);
    }

    pub fn open_projects(&mut self, active_index: Option<usize>, count: usize) {
        if self.mode == Mode::Projects {
            return;
        }
        self.switcher = project_switcher(active_index, count);
        self.push_screen(Mode::Projects);
    }

    pub fn open_memory(&mut self) {
        if self.mode == Mode::Memory {
            return;
        }
        self.memory = MemoryPanel::default();
        self.push_screen(Mode::Memory);
    }

    pub fn open_help(&mut self) {
        if self.mode == Mode::Help {
            self.help_scroll = 0;
            return;
        }
        self.help_scroll = 0;
        self.push_screen(Mode::Help);
    }

    pub fn open_prompt(&mut self, prompt: Prompt) {
        self.prompt = Some(prompt);
        self.push_screen(Mode::Prompt);
    }

    pub fn open_pane_picker(&mut self, request: PaneRequest) {
        self.pane_picker = Some(PanePicker {
            selected: 0,
            request,
        });
        self.push_screen(Mode::Integrations);
    }

    pub fn close_overlay(&mut self) {
        self.pop_screen();
    }

    pub fn set_memory_docs(&mut self, docs: Vec<DocSummary>, warning: Option<String>) {
        self.memory.docs = docs;
        self.memory.warning = warning;
        self.memory.selected = self
            .memory
            .selected
            .min(self.memory.docs.len().saturating_sub(1));
        self.memory.error = None;
        if self.memory.docs.is_empty() {
            self.memory.preview = None;
            self.memory.preview_slug = None;
            self.memory.preview_title.clear();
        }
    }

    pub fn set_memory_preview(&mut self, slug: &str, title: String, body: String) {
        if self.memory.preview_slug.as_deref() != Some(slug) {
            self.memory.scroll = 0;
        }
        self.memory.preview_slug = Some(slug.to_owned());
        self.memory.preview_title = title;
        self.memory.preview = Some(body);
    }

    pub fn set_memory_error(&mut self, message: impl Into<String>) {
        if self.mode == Mode::Prompt {
            self.pop_screen();
        }
        self.memory.error = Some(message.into());
        self.memory.preview = None;
        self.memory.preview_slug = None;
        self.memory.scroll = 0;
    }

    pub fn visible_docs(&self) -> Vec<&DocSummary> {
        self.memory
            .docs
            .iter()
            .filter(|doc| doc_visible(doc, &self.memory.filter))
            .collect()
    }

    pub fn visible_archived_docs(&self) -> Vec<&ArchivedSummary> {
        self.memory
            .archived_docs
            .iter()
            .filter(|doc| archived_doc_visible(doc, &self.memory.filter))
            .collect()
    }

    pub fn selected_memory_slug(&self) -> Option<String> {
        self.visible_docs()
            .get(self.memory.selected)
            .map(|doc| doc.slug.clone())
    }
}

fn project_switcher(active_index: Option<usize>, count: usize) -> ProjectSwitcher {
    ProjectSwitcher {
        selected: active_index.unwrap_or(0).min(count.saturating_sub(1)),
        ..Default::default()
    }
}

fn filter_matches(needle: &str, values: &[&str]) -> bool {
    let needle = needle.trim().to_lowercase();
    needle.is_empty()
        || values
            .iter()
            .any(|value| value.to_lowercase().contains(&needle))
}

pub fn project_visible(project: &ProjectSummary, filter: &str) -> bool {
    filter_matches(filter, &[&project.name, &project.cwd.to_string_lossy()])
}

pub fn archived_project_visible(project: &ArchivedProjectItem, filter: &str) -> bool {
    filter_matches(filter, &[&project.name, &project.cwd.to_string_lossy()])
}

pub fn doc_visible(doc: &DocSummary, filter: &str) -> bool {
    filter_matches(
        filter,
        &[
            &doc.title,
            &doc.slug,
            doc.kind.as_str(),
            &doc.tags.join(" "),
        ],
    )
}

pub fn archived_doc_visible(doc: &ArchivedSummary, filter: &str) -> bool {
    filter_matches(filter, &[&doc.title, &doc.slug, doc.kind.as_str()])
}

#[derive(Debug, Clone)]
pub struct Rendered {
    pub buffer: Buffer,
    pub cursor: Option<(u16, u16)>,
}

/// Renders the whole UI into a fresh buffer.
pub use render::render;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_editing_moves_the_cursor() {
        let mut prompt = Prompt::new(PromptKind::NewProject, "dir: ", "/tmp");
        prompt.left();
        prompt.insert('x');
        assert_eq!(prompt.text(), "/tmxp");
        prompt.home();
        prompt.delete();
        assert_eq!(prompt.text(), "tmxp");
        prompt.end();
        prompt.backspace();
        assert_eq!(prompt.text(), "tmx");
    }

    #[test]
    fn memory_selection_clamps() {
        let mut ui = UiState::new(PathBuf::from("/tmp"));
        ui.open_memory();
        ui.memory.selected = 5;
        ui.set_memory_docs(Vec::new(), None);
        assert_eq!(ui.memory.selected, 0);
        assert!(ui.selected_memory_slug().is_none());
    }
}
