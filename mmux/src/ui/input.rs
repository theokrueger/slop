//! Keyboard handling. UI code returns an [`Action`]; the server performs the
//! side effects. This keeps key bindings testable without spawning PTYs.

use std::path::PathBuf;

use uuid::Uuid;

use crate::integrations::PaneIntegration;
use crate::protocol::{KeyCodeMsg, KeyEventMsg};
use crate::session::layout::Direction;
use crate::session::{PaneId, ProjectId, Session, View};
use crate::ui::{
    Mode, Pending, PendingAction, Prompt, PromptKind, PromptTarget, UiState,
    archived_project_visible, project_visible,
};

/// Rows moved by PageUp/PageDown in list screens.
const PAGE_STEP: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    /// Write these bytes to the focused pane.
    Forward(Vec<u8>),
    /// Walk the focused pane's history by this many pages: positive for older
    /// lines, negative back towards the live screen.
    ScrollPane(i8),
    /// Write the kill buffer (the last copied selection) into the focused pane.
    PasteKillBuffer,
    CloseClient,
    ClosePane,
    ToggleMonocle,
    Focus(Direction),
    SwitchProject(ProjectId),
    CreateProject {
        cwd: PathBuf,
        name: String,
    },
    /// Open the interactive directory picker at this path.
    OpenProjectPicker(PathBuf),
    /// Choose the highlighted directory as the project working directory.
    ChooseProjectPath,
    /// Browse into the highlighted child directory.
    EnterPathDir,
    /// Move the picker to the parent directory.
    PathPickerParent,
    /// Create a child directory inside the picker's current directory.
    CreateDirectory {
        parent: PathBuf,
        name: String,
    },
    /// Delete the confirmed child directory when it is empty.
    DeleteDirectory(PathBuf),
    /// Split the focused pane and put a fresh integration selector there.
    SplitPane(Direction),
    /// Move a selector pane's highlight by `delta` rows.
    MoveSelector {
        pane: PaneId,
        delta: isize,
    },
    /// Chainload `integration` into a selector pane.
    CommitSelector {
        pane: PaneId,
        integration: PaneIntegration,
    },
    ArchiveProject(ProjectId),
    RestoreProject(Uuid),
    DeleteProject(Uuid),
    RenameProject {
        id: ProjectId,
        name: String,
    },
    CreateMemory(String),
    ArchiveMemory(String),
    RestoreMemory(String),
    DeleteMemory(String),
    LoadArchives,
    LoadMemory,
    ReadMemory(String),
    EditMemory(String),
    RenameMemory {
        slug: String,
        title: String,
    },
}

pub fn handle_key(ui: &mut UiState, session: &Session, key: &KeyEventMsg) -> Action {
    if !key.modifiers.control && !key.modifiers.alt {
        ui.clear_status();
    }
    if ui.prefix {
        return handle_prefix(ui, session, key);
    }
    // The prefix is global to pane views and full-screen text screens.
    if matches!(
        ui.mode,
        Mode::Normal | Mode::Projects | Mode::PathPicker | Mode::Memory
    ) && !ui.switcher.filter_editing
        && !ui.memory.filter_editing
        && is_control(key, 'v')
    {
        ui.prefix = true;
        return Action::None;
    }
    // A selector pane owns the keys while it has focus.
    if ui.mode == Mode::Normal
        && let Some(pane) = session.view_focused_selector(&ui.view)
    {
        return handle_selector(session, &ui.view, pane, key);
    }
    match ui.mode {
        Mode::Normal => handle_normal(key),
        Mode::Projects => handle_projects(ui, session, key),
        Mode::PathPicker => handle_path_picker(ui, key),
        Mode::Memory => handle_memory(ui, key),
        Mode::Help => handle_help(ui, key),
        Mode::Prompt => handle_prompt(ui, key),
    }
}

fn handle_normal(key: &KeyEventMsg) -> Action {
    // Shift+PgUp/PgDn walks the pane's own history, the way a terminal does;
    // the unmodified keys belong to the program in the pane.
    if key.modifiers.shift {
        match key.code {
            KeyCodeMsg::PageUp => return Action::ScrollPane(1),
            KeyCodeMsg::PageDown => return Action::ScrollPane(-1),
            _ => {}
        }
    }
    let bytes = key.to_bytes();
    if bytes.is_empty() {
        Action::None
    } else {
        Action::Forward(bytes)
    }
}

fn handle_prefix(ui: &mut UiState, session: &Session, key: &KeyEventMsg) -> Action {
    let origin = ui.mode;
    ui.prefix = false;

    if is_control(key, 'v') {
        if origin == Mode::Normal {
            return Action::Forward(vec![0x16]);
        }
        return Action::None;
    }
    if is_control(key, 't') || is_plain_char(key, 't') {
        show_projects(ui, session);
        return Action::None;
    }
    // C-m is Enter on a terminal.
    if is_control(key, 'm') || is_plain_char(key, 'm') || matches!(key.code, KeyCodeMsg::Enter) {
        ui.open_memory();
        return Action::LoadMemory;
    }
    if is_control(key, 'd') {
        return Action::CloseClient;
    }
    if is_control(key, 'g') {
        return Action::None;
    }
    if is_control(key, 'h') || matches!(key.code, KeyCodeMsg::Backspace) || is_plain_char(key, 'h')
    {
        ui.open_help();
        return Action::None;
    }

    // Pane operations only make sense from the pane screen.
    if origin != Mode::Normal {
        return Action::None;
    }

    if is_control(key, '0') || is_plain_char(key, '0') {
        return Action::ClosePane;
    }
    if is_control(key, '1') || is_plain_char(key, '1') {
        return Action::ToggleMonocle;
    }
    if is_control(key, '2') || is_plain_char(key, '2') {
        return Action::SplitPane(Direction::Down);
    }
    if is_control(key, '3') || is_plain_char(key, '3') {
        return Action::SplitPane(Direction::Right);
    }
    if is_control(key, 'p') || is_plain_char(key, 'p') {
        return Action::PasteKillBuffer;
    }
    let focus = match key.code {
        KeyCodeMsg::Up => Some(Direction::Up),
        KeyCodeMsg::Down => Some(Direction::Down),
        KeyCodeMsg::Left => Some(Direction::Left),
        KeyCodeMsg::Right => Some(Direction::Right),
        _ => None,
    };
    if let Some(direction) = focus {
        return Action::Focus(direction);
    }
    Action::None
}

fn handle_projects(ui: &mut UiState, session: &Session, key: &KeyEventMsg) -> Action {
    if let Some(action) = handle_pending(&mut ui.switcher.pending, key, |action| match action {
        PendingAction::ArchiveProject(id) => Action::ArchiveProject(id),
        PendingAction::RestoreProject(id) => Action::RestoreProject(id),
        PendingAction::DeleteProject(id) => Action::DeleteProject(id),
        _ => Action::None,
    }) {
        return action;
    }

    if ui.switcher.filter_editing {
        edit_filter(
            &mut ui.switcher.filter,
            &mut ui.switcher.filter_editing,
            &mut ui.switcher.selected,
            key,
        );
        return Action::None;
    }

    if is_control(key, 'g') || matches!(key.code, KeyCodeMsg::Esc) {
        ui.pop_screen();
        return Action::None;
    }
    if is_control(key, 's') {
        ui.switcher.filter_editing = true;
        return Action::None;
    }
    if is_control(key, 'b') {
        ui.switcher.archived = !ui.switcher.archived;
        ui.switcher.selected = 0;
        return Action::LoadArchives;
    }
    if is_control(key, 'n') || is_plain_char(key, 'n') {
        return Action::OpenProjectPicker(PathBuf::from(default_dir(ui, session)));
    }

    let projects = session.projects();
    let live: Vec<_> = projects
        .iter()
        .filter(|project| project_visible(project, &ui.switcher.filter))
        .collect();
    let archived: Vec<_> = ui
        .switcher
        .archived_items
        .iter()
        .filter(|project| archived_project_visible(project, &ui.switcher.filter))
        .collect();
    let count = if ui.switcher.archived {
        archived.len()
    } else {
        live.len()
    };
    if count == 0 {
        ui.switcher.selected = 0;
        return Action::None;
    }
    ui.switcher.selected = ui.switcher.selected.min(count - 1);

    if is_control(key, 'd') {
        if ui.switcher.archived {
            if let Some(project) = archived.get(ui.switcher.selected) {
                ui.switcher.pending = Some(Pending {
                    action: PendingAction::DeleteProject(project.id),
                    label: project.name.clone(),
                });
            }
        } else if let Some(project) = live.get(ui.switcher.selected) {
            ui.switcher.pending = Some(Pending {
                action: PendingAction::ArchiveProject(project.id),
                label: project.name.clone(),
            });
        }
        return Action::None;
    }

    if is_control(key, 'r') {
        if !ui.switcher.archived
            && let Some(project) = live.get(ui.switcher.selected)
        {
            ui.open_prompt(Prompt::rename(
                PromptKind::RenameProject,
                PromptTarget::Project(project.id),
                "rename project: ",
                project.name.clone(),
            ));
        }
        return Action::None;
    }

    if let Some(delta) = selection_delta(key) {
        move_selection(&mut ui.switcher.selected, delta, count - 1);
        return Action::None;
    }
    if matches!(key.code, KeyCodeMsg::Enter) {
        if ui.switcher.archived {
            if let Some(project) = archived.get(ui.switcher.selected) {
                ui.switcher.pending = Some(Pending {
                    action: PendingAction::RestoreProject(project.id),
                    label: project.name.clone(),
                });
            }
        } else if let Some(project) = live.get(ui.switcher.selected) {
            let id = project.id;
            ui.reset_to_project();
            return Action::SwitchProject(id);
        }
    }
    Action::None
}

fn handle_memory(ui: &mut UiState, key: &KeyEventMsg) -> Action {
    if let Some(action) = handle_pending(&mut ui.memory.pending, key, |action| match action {
        PendingAction::ArchiveMemory(slug) => Action::ArchiveMemory(slug),
        PendingAction::RestoreMemory(id) => Action::RestoreMemory(id),
        PendingAction::DeleteMemory(id) => Action::DeleteMemory(id),
        _ => Action::None,
    }) {
        return action;
    }

    if ui.memory.filter_editing {
        if !edit_filter(
            &mut ui.memory.filter,
            &mut ui.memory.filter_editing,
            &mut ui.memory.selected,
            key,
        ) {
            return Action::None;
        }
        if ui.memory.archived {
            return Action::None;
        }
        return ui
            .selected_memory_slug()
            .map_or(Action::None, Action::ReadMemory);
    }

    if is_control(key, 'g') || matches!(key.code, KeyCodeMsg::Esc) {
        ui.pop_screen();
        return Action::None;
    }
    if is_control(key, 's') {
        ui.memory.filter_editing = true;
        return Action::None;
    }
    if is_control(key, 'b') {
        ui.memory.archived = !ui.memory.archived;
        ui.memory.selected = 0;
        return Action::LoadArchives;
    }
    if is_control(key, 'n') || is_plain_char(key, 'n') {
        ui.open_prompt(Prompt::new(PromptKind::NewMemory, "new memory title: ", ""));
        return Action::None;
    }

    let count = visible_memory_count(ui);
    if count == 0 {
        ui.memory.selected = 0;
        return Action::None;
    }
    ui.memory.selected = ui.memory.selected.min(count - 1);

    if is_control(key, 'd') {
        let pending = pending_memory_delete(ui);
        ui.memory.pending = pending;
        return Action::None;
    }

    if is_control(key, 'r') {
        if !ui.memory.archived {
            let prompt = pending_memory_rename(ui);
            if let Some(prompt) = prompt {
                ui.open_prompt(prompt);
            }
        }
        return Action::None;
    }

    if is_control(key, 'u') {
        ui.memory.scroll = ui.memory.scroll.saturating_sub(PAGE_STEP as u16);
        return Action::None;
    }
    if is_control(key, 'f') {
        ui.memory.scroll = ui.memory.scroll.saturating_add(PAGE_STEP as u16);
        return Action::None;
    }

    if let Some(delta) = selection_delta(key) {
        move_selection(&mut ui.memory.selected, delta, count - 1);
        if !ui.memory.archived
            && let Some(slug) = ui.selected_memory_slug()
        {
            ui.memory.scroll = 0;
            return Action::ReadMemory(slug);
        }
        return Action::None;
    }
    if matches!(key.code, KeyCodeMsg::Enter) {
        if ui.memory.archived {
            let pending = pending_memory_restore(ui);
            ui.memory.pending = pending;
            return Action::None;
        }
        if let Some(slug) = ui.selected_memory_slug() {
            ui.memory.scroll = 0;
            return Action::EditMemory(slug);
        }
    }
    Action::None
}

fn handle_help(ui: &mut UiState, key: &KeyEventMsg) -> Action {
    if is_control(key, 'g')
        || is_control(key, 'h')
        || matches!(
            key.code,
            KeyCodeMsg::Esc | KeyCodeMsg::Backspace | KeyCodeMsg::Enter
        )
        || is_plain_char(key, 'q')
        || is_plain_char(key, 'h')
    {
        ui.pop_screen();
        return Action::None;
    }
    match key.code {
        KeyCodeMsg::Up => {
            ui.help_scroll = ui.help_scroll.saturating_sub(1);
        }
        KeyCodeMsg::Down => {
            ui.help_scroll = ui.help_scroll.saturating_add(1);
        }
        KeyCodeMsg::PageUp => {
            ui.help_scroll = ui.help_scroll.saturating_sub(10);
        }
        KeyCodeMsg::PageDown => {
            ui.help_scroll = ui.help_scroll.saturating_add(10);
        }
        KeyCodeMsg::Home => ui.help_scroll = 0,
        KeyCodeMsg::End => ui.help_scroll = u16::MAX,
        _ => {}
    }
    Action::None
}

fn handle_selector(session: &Session, view: &View, pane: PaneId, key: &KeyEventMsg) -> Action {
    if let Some(delta) = selection_delta(key) {
        return Action::MoveSelector { pane, delta };
    }
    if matches!(key.code, KeyCodeMsg::Enter) {
        let selected = session.view_selector_selected(view, pane).unwrap_or(0);
        let integration = PaneIntegration::ALL[selected.min(PaneIntegration::ALL.len() - 1)];
        return Action::CommitSelector { pane, integration };
    }
    Action::None
}

fn handle_prompt(ui: &mut UiState, key: &KeyEventMsg) -> Action {
    let Some(kind) = ui.prompt.as_ref().map(|prompt| prompt.kind) else {
        ui.mode = Mode::Normal;
        return Action::None;
    };
    if is_control(key, 'g') || matches!(key.code, KeyCodeMsg::Esc) {
        ui.pop_screen();
        return Action::None;
    }
    let Some(prompt) = ui.prompt.as_mut() else {
        ui.pop_screen();
        return Action::None;
    };
    match key.code {
        KeyCodeMsg::Enter => {
            let value = prompt.text().trim().to_owned();
            let target = prompt.target.clone();
            ui.prompt = None;
            if value.is_empty() {
                ui.pop_screen();
                return Action::None;
            }
            return match kind {
                PromptKind::NewProjectName => match target {
                    Some(PromptTarget::NewProjectDir(cwd)) => {
                        Action::CreateProject { cwd, name: value }
                    }
                    _ => {
                        ui.pop_screen();
                        Action::None
                    }
                },
                PromptKind::NewDirectory => match target {
                    Some(PromptTarget::NewDirectory(parent)) => Action::CreateDirectory {
                        parent,
                        name: value,
                    },
                    _ => {
                        ui.pop_screen();
                        Action::None
                    }
                },
                PromptKind::NewMemory => Action::CreateMemory(value),
                PromptKind::RenameProject => match target {
                    Some(PromptTarget::Project(id)) => Action::RenameProject { id, name: value },
                    _ => {
                        ui.pop_screen();
                        Action::None
                    }
                },
                PromptKind::RenameMemory => match target {
                    Some(PromptTarget::Memory(slug)) => Action::RenameMemory { slug, title: value },
                    _ => {
                        ui.pop_screen();
                        Action::None
                    }
                },
            };
        }
        KeyCodeMsg::Backspace => prompt.backspace(),
        KeyCodeMsg::Delete => prompt.delete(),
        KeyCodeMsg::Left => prompt.left(),
        KeyCodeMsg::Right => prompt.right(),
        KeyCodeMsg::Home => prompt.home(),
        KeyCodeMsg::End => prompt.end(),
        KeyCodeMsg::Char(c) if key.modifiers.control => {
            if c.eq_ignore_ascii_case(&'u') {
                prompt.value.clear();
                prompt.cursor = 0;
            } else if c.eq_ignore_ascii_case(&'a') {
                prompt.home();
            } else if c.eq_ignore_ascii_case(&'e') {
                prompt.end();
            }
        }
        KeyCodeMsg::Char(c) if !key.modifiers.alt => prompt.insert(c),
        _ => {}
    }
    Action::None
}

fn handle_path_picker(ui: &mut UiState, key: &KeyEventMsg) -> Action {
    if let Some(picker) = ui.path_picker.as_mut()
        && let Some(action) = handle_pending(&mut picker.pending, key, |action| match action {
            PendingAction::DeleteDirectory(path) => Action::DeleteDirectory(path),
            _ => Action::None,
        })
    {
        return action;
    }
    if is_control(key, 'g') || matches!(key.code, KeyCodeMsg::Esc) {
        if let Some(picker) = ui.path_picker.as_mut()
            && !picker.query.is_empty()
        {
            picker.clear_query();
            return Action::None;
        }
        ui.pop_screen();
        return Action::None;
    }
    if is_control(key, 'u') {
        if let Some(picker) = ui.path_picker.as_mut() {
            picker.clear_query();
        }
        return Action::None;
    }
    if is_control(key, 'h') {
        if let Some(picker) = ui.path_picker.as_mut() {
            picker.toggle_hidden();
        }
        return Action::None;
    }
    if is_control(key, 'n') {
        let Some((cwd, default_name)) = ui.path_picker.as_ref().map(|picker| {
            (
                picker.cwd.clone(),
                picker.new_directory_name().unwrap_or_default().to_owned(),
            )
        }) else {
            ui.pop_screen();
            return Action::None;
        };
        let mut prompt = Prompt::new(PromptKind::NewDirectory, "new directory: ", default_name);
        prompt.target = Some(PromptTarget::NewDirectory(cwd));
        ui.open_prompt(prompt);
        return Action::None;
    }
    if is_control(key, 'd') {
        let target = ui.path_picker.as_ref().and_then(|picker| {
            picker.selected_directory().map(|path| {
                let label = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                (path.to_path_buf(), label)
            })
        });
        match target {
            Some((path, label)) => {
                if let Some(picker) = ui.path_picker.as_mut() {
                    picker.pending = Some(Pending {
                        action: PendingAction::DeleteDirectory(path),
                        label,
                    });
                }
            }
            None => ui.set_error("highlight a child directory to delete"),
        }
        return Action::None;
    }
    let Some(picker) = ui.path_picker.as_mut() else {
        ui.pop_screen();
        return Action::None;
    };
    let last = picker.entries.len().saturating_sub(1);
    if let Some(delta) = selection_delta(key) {
        move_selection(&mut picker.selected, delta, last);
        return Action::None;
    }
    match key.code {
        KeyCodeMsg::Enter => return Action::ChooseProjectPath,
        KeyCodeMsg::Right => return Action::EnterPathDir,
        KeyCodeMsg::Left => {
            picker.clear_query();
            return Action::PathPickerParent;
        }
        KeyCodeMsg::Backspace => {
            if !picker.pop_query() {
                return Action::PathPickerParent;
            }
        }
        KeyCodeMsg::Char(ch) if !key.modifiers.control && !key.modifiers.alt => {
            picker.push_query(ch);
        }
        _ => {}
    }
    Action::None
}

/// Signed rows moved by Up/Down/PageUp/PageDown in list screens.
fn selection_delta(key: &KeyEventMsg) -> Option<isize> {
    match key.code {
        KeyCodeMsg::Up => Some(-1),
        KeyCodeMsg::Down => Some(1),
        KeyCodeMsg::PageUp => Some(-(PAGE_STEP as isize)),
        KeyCodeMsg::PageDown => Some(PAGE_STEP as isize),
        _ => None,
    }
}

/// Applies `delta` rows to `selected`, clamped to `last`, the highest row.
fn move_selection(selected: &mut usize, delta: isize, last: usize) {
    if delta < 0 {
        *selected = selected.saturating_sub(delta.unsigned_abs());
    } else {
        *selected = (*selected + delta as usize).min(last);
    }
}

/// Handles keys while a destructive action waits for confirmation. `confirm`
/// turns the pending action into the action to run; it only runs on `y`.
/// Returns `None` when nothing was pending, so the caller keeps handling.
fn handle_pending(
    pending: &mut Option<Pending>,
    key: &KeyEventMsg,
    confirm: impl FnOnce(PendingAction) -> Action,
) -> Option<Action> {
    if pending.is_none() {
        return None;
    }
    if is_control(key, 'g') || matches!(key.code, KeyCodeMsg::Esc) {
        *pending = None;
        return Some(Action::None);
    }
    if is_plain_char(key, 'y') {
        let confirmed = pending
            .take()
            .map_or(Action::None, |pending| confirm(pending.action));
        return Some(confirmed);
    }
    if is_plain_char(key, 'n') {
        *pending = None;
    }
    Some(Action::None)
}

/// Applies filter-editing keys. Returns true when the filter text changed, so
/// callers can refresh their selection-dependent state.
fn edit_filter(
    filter: &mut String,
    filter_editing: &mut bool,
    selected: &mut usize,
    key: &KeyEventMsg,
) -> bool {
    if is_control(key, 'g') {
        filter.clear();
        *filter_editing = false;
        *selected = 0;
        return true;
    }
    if matches!(key.code, KeyCodeMsg::Enter) {
        *filter_editing = false;
        return false;
    }
    if matches!(key.code, KeyCodeMsg::Backspace) {
        filter.pop();
        *selected = 0;
        return true;
    }
    if let KeyCodeMsg::Char(ch) = key.code
        && !key.modifiers.control
        && !key.modifiers.alt
    {
        filter.push(ch);
        *selected = 0;
        return true;
    }
    false
}

/// Number of rows the memory list shows for the current mode.
fn visible_memory_count(ui: &UiState) -> usize {
    if ui.memory.archived {
        ui.visible_archived_docs().len()
    } else {
        ui.visible_docs().len()
    }
}

/// Archive (live) or delete (archived) confirmation for the highlighted row.
fn pending_memory_delete(ui: &UiState) -> Option<Pending> {
    if ui.memory.archived {
        let archived = ui.visible_archived_docs();
        let doc = archived.get(ui.memory.selected)?;
        Some(Pending {
            action: PendingAction::DeleteMemory(doc.id.clone()),
            label: doc.title.clone(),
        })
    } else {
        let live = ui.visible_docs();
        let doc = live.get(ui.memory.selected)?;
        Some(Pending {
            action: PendingAction::ArchiveMemory(doc.slug.clone()),
            label: doc.title.clone(),
        })
    }
}

/// Restore confirmation for the highlighted archived row.
fn pending_memory_restore(ui: &UiState) -> Option<Pending> {
    let archived = ui.visible_archived_docs();
    let doc = archived.get(ui.memory.selected)?;
    Some(Pending {
        action: PendingAction::RestoreMemory(doc.id.clone()),
        label: doc.title.clone(),
    })
}

/// Rename prompt for the highlighted live row.
fn pending_memory_rename(ui: &UiState) -> Option<Prompt> {
    let live = ui.visible_docs();
    let doc = live.get(ui.memory.selected)?;
    Some(Prompt::rename(
        PromptKind::RenameMemory,
        PromptTarget::Memory(doc.slug.clone()),
        "rename memory: ",
        doc.title.clone(),
    ))
}

fn default_dir(ui: &UiState, session: &Session) -> String {
    session
        .view_project(&session.resolve(&ui.view))
        .map(|project| project.cwd.to_string_lossy().into_owned())
        .unwrap_or_else(|| ui.default_project_dir.to_string_lossy().into_owned())
}

fn show_projects(ui: &mut UiState, session: &Session) {
    let projects = session.projects();
    let view = session.resolve(&ui.view);
    let active = projects
        .iter()
        .position(|project| Some(project.id) == view.project);
    ui.open_projects(active, projects.len());
}

fn is_control(key: &KeyEventMsg, ch: char) -> bool {
    key.modifiers.control && matches!(&key.code, KeyCodeMsg::Char(c) if c.eq_ignore_ascii_case(&ch))
}

fn is_plain_char(key: &KeyEventMsg, ch: char) -> bool {
    !key.modifiers.control
        && !key.modifiers.alt
        && matches!(&key.code, KeyCodeMsg::Char(c) if c.eq_ignore_ascii_case(&ch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Session, SessionConfig};

    fn session() -> (tempfile::TempDir, Session, UiState) {
        let dir = tempfile::TempDir::new().unwrap();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let config = SessionConfig::new((24, 80), None);
        let mut session = Session::new(config, events);
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("api".into()),
                PaneIntegration::Bash,
            )
            .unwrap();
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("web".into()),
                PaneIntegration::Bash,
            )
            .unwrap();
        let ui = UiState::new(dir.path().to_path_buf());
        (dir, session, ui)
    }

    fn shifted(code: KeyCodeMsg) -> KeyEventMsg {
        KeyEventMsg::new(
            code,
            crate::protocol::KeyModifiers {
                control: false,
                alt: false,
                shift: true,
            },
        )
    }

    fn ctrl(ch: char) -> KeyEventMsg {
        KeyEventMsg::new(
            KeyCodeMsg::Char(ch),
            crate::protocol::KeyModifiers {
                control: true,
                alt: false,
                shift: false,
            },
        )
    }

    fn plain(code: KeyCodeMsg) -> KeyEventMsg {
        KeyEventMsg::plain(code)
    }

    fn doc(slug: &str, title: &str) -> crate::memory::DocSummary {
        crate::memory::DocSummary {
            slug: slug.into(),
            title: title.into(),
            kind: crate::memory::DocKind::Note,
            tags: Vec::new(),
            created: "2026-01-01T00:00:00Z".into(),
            updated: "2026-01-01T00:00:00Z".into(),
            author: "user".into(),
        }
    }

    #[test]
    fn c_v_is_a_prefix_and_c_v_c_v_forwards_c_v() {
        let (dir, session, mut ui) = session();
        assert_eq!(handle_key(&mut ui, &session, &ctrl('v')), Action::None);
        assert!(ui.prefix);
        assert_eq!(
            handle_key(&mut ui, &session, &ctrl('v')),
            Action::Forward(vec![0x16])
        );
        assert!(!ui.prefix);
        drop(dir);
    }

    #[test]
    fn normal_keys_are_forwarded() {
        let (dir, session, mut ui) = session();
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::Forward(vec![b'\r'])
        );
        drop(dir);
    }

    #[test]
    fn canceling_the_project_path_picker_returns_to_projects() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        assert_eq!(ui.mode, Mode::Projects);
        ui.open_path_picker(crate::ui::PathPicker::new(
            dir.path().to_path_buf(),
            Vec::new(),
        ));
        assert_eq!(ui.mode, Mode::PathPicker);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Esc));
        assert_eq!(ui.mode, Mode::Projects);
        drop(dir);
    }

    #[test]
    fn c_r_renames_the_selected_project() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        handle_key(&mut ui, &session, &ctrl('r'));
        assert_eq!(ui.mode, Mode::Prompt);
        let prompt = ui.prompt.as_ref().unwrap();
        assert_eq!(prompt.kind, PromptKind::RenameProject);
        assert_eq!(prompt.text(), "web");
        handle_key(&mut ui, &session, &ctrl('u'));
        for ch in "renamed".chars() {
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char(ch)));
        }
        let action = handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter));
        let Action::RenameProject { id, name } = action else {
            panic!("expected rename action");
        };
        assert_eq!(name, "renamed");
        assert_eq!(
            session
                .projects()
                .iter()
                .find(|project| project.id == id)
                .unwrap()
                .name,
            "web"
        );
        drop(dir);
    }

    #[test]
    fn c_r_renames_the_selected_memory() {
        let (dir, session, mut ui) = session();
        ui.open_memory();
        ui.memory.docs.push(doc("note", "Note"));
        handle_key(&mut ui, &session, &ctrl('r'));
        assert_eq!(ui.mode, Mode::Prompt);
        assert_eq!(ui.prompt.as_ref().unwrap().kind, PromptKind::RenameMemory);
        assert_eq!(ui.prompt.as_ref().unwrap().text(), "Note");
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::RenameMemory {
                slug: "note".into(),
                title: "Note".into(),
            }
        );
        ui.pop_screen();
        assert_eq!(ui.mode, Mode::Memory);
        ui.memory.archived = true;
        assert_eq!(handle_key(&mut ui, &session, &ctrl('r')), Action::None);
        drop(dir);
    }

    #[test]
    fn the_prefix_pastes_the_kill_buffer() {
        let (dir, mut session, mut ui) = session();
        // C-v is the prefix; C-p then asks for the copied text.
        assert_eq!(handle_key(&mut ui, &session, &ctrl('v')), Action::None);
        assert!(ui.prefix);
        assert_eq!(
            handle_key(&mut ui, &session, &ctrl('p')),
            Action::PasteKillBuffer
        );
        assert!(!ui.prefix);
        session.shutdown();
        drop(dir);
    }

    #[test]
    fn shift_paging_walks_the_pane_history() {
        let (dir, mut session, mut ui) = session();
        assert_eq!(
            handle_key(&mut ui, &session, &shifted(KeyCodeMsg::PageUp)),
            Action::ScrollPane(1)
        );
        assert_eq!(
            handle_key(&mut ui, &session, &shifted(KeyCodeMsg::PageDown)),
            Action::ScrollPane(-1)
        );
        // Unshifted paging belongs to the program in the pane.
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageUp)),
            Action::Forward(b"\x1b[5~".to_vec())
        );
        session.shutdown();
        drop(dir);
    }

    #[test]
    fn help_scrolls_and_closes() {
        let (dir, session, mut ui) = session();
        ui.open_help();
        assert_eq!(ui.help_scroll, 0);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Down));
        assert_eq!(ui.help_scroll, 1);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageDown));
        assert_eq!(ui.help_scroll, 11);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Home));
        assert_eq!(ui.help_scroll, 0);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::End));
        assert_eq!(ui.help_scroll, u16::MAX);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Esc));
        assert_eq!(ui.mode, Mode::Normal);
        drop(dir);
    }

    #[test]
    fn selector_navigation_and_commit() {
        let (dir, mut session, mut ui) = session();
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("select".into()),
                PaneIntegration::Select,
            )
            .unwrap();
        let pane = session.focused_selector().unwrap();

        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageDown)),
            Action::MoveSelector {
                pane,
                delta: PAGE_STEP as isize,
            }
        );
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('j'))),
            Action::None
        );
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('k'))),
            Action::None
        );
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageUp)),
            Action::MoveSelector {
                pane,
                delta: -(PAGE_STEP as isize),
            }
        );

        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Down)),
            Action::MoveSelector { pane, delta: 1 }
        );
        assert!(session.move_selector(pane, 1));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Down)),
            Action::MoveSelector { pane, delta: 1 }
        );
        assert!(session.move_selector(pane, 1));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::CommitSelector {
                pane,
                integration: PaneIntegration::Emacs,
            }
        );
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('x'))),
            Action::None
        );

        handle_key(&mut ui, &session, &ctrl('v'));
        assert!(ui.prefix);
        assert_eq!(
            handle_key(&mut ui, &session, &ctrl('d')),
            Action::CloseClient
        );
        session.shutdown();
        drop(dir);
    }

    #[test]
    fn split_and_focus_bindings() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('2'))),
            Action::SplitPane(Direction::Down)
        );

        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('1'))),
            Action::ToggleMonocle
        );

        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('3'))),
            Action::SplitPane(Direction::Right)
        );

        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Up)),
            Action::Focus(Direction::Up)
        );
        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(
            handle_key(&mut ui, &session, &ctrl('v')),
            Action::Forward(vec![0x16])
        );
        drop(dir);
    }

    #[test]
    fn directional_split_letters_are_not_bound() {
        let (dir, session, mut ui) = session();
        for key in [
            ctrl('u'),
            ctrl('l'),
            ctrl('r'),
            plain(KeyCodeMsg::Char('u')),
            plain(KeyCodeMsg::Char('d')),
            plain(KeyCodeMsg::Char('l')),
            plain(KeyCodeMsg::Char('r')),
        ] {
            handle_key(&mut ui, &session, &ctrl('v'));
            assert_eq!(handle_key(&mut ui, &session, &key), Action::None);
            assert_eq!(ui.mode, Mode::Normal);
        }
        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(
            handle_key(&mut ui, &session, &ctrl('d')),
            Action::CloseClient
        );
        drop(dir);
    }

    #[test]
    fn project_switcher_selects_and_switches() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(handle_key(&mut ui, &session, &ctrl('t')), Action::None);
        assert_eq!(ui.mode, Mode::Projects);
        assert_eq!(ui.switcher.selected, 1);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Up));
        let action = handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter));
        let Action::SwitchProject(id) = action else {
            panic!("expected switch action, got {action:?}");
        };
        assert_eq!(session.projects()[0].id, id);
        assert_eq!(ui.mode, Mode::Normal);
        drop(dir);
    }

    #[test]
    fn c_d_starts_an_archive_confirmation() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        assert_eq!(handle_key(&mut ui, &session, &ctrl('d')), Action::None);
        assert!(ui.switcher.pending.is_some());
        let action = handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('n')));
        assert_eq!(action, Action::None);
        assert!(ui.switcher.pending.is_none());
        drop(dir);
    }

    #[test]
    fn c_d_in_archive_confirms_permanent_delete() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        ui.switcher.archived = true;
        ui.switcher
            .archived_items
            .push(crate::ui::ArchivedProjectItem {
                id: uuid::Uuid::new_v4(),
                name: "old".into(),
                cwd: dir.path().to_path_buf(),
            });
        ui.switcher.selected = 0;
        handle_key(&mut ui, &session, &ctrl('d'));
        assert!(matches!(
            ui.switcher.pending.as_ref().map(|pending| &pending.action),
            Some(PendingAction::DeleteProject(_))
        ));
        let action = handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('y')));
        assert!(matches!(action, Action::DeleteProject(_)));

        ui.mode = Mode::Memory;
        ui.memory.archived = true;
        ui.memory
            .archived_docs
            .push(crate::memory::ops::ArchivedSummary {
                id: "1".into(),
                slug: "old".into(),
                title: "Old".into(),
                kind: crate::memory::DocKind::Note,
                archived_at: "2026-11-16T00:00:00Z".into(),
            });
        ui.memory.selected = 0;
        handle_key(&mut ui, &session, &ctrl('d'));
        assert!(matches!(
            ui.memory.pending.as_ref().map(|pending| &pending.action),
            Some(PendingAction::DeleteMemory(_))
        ));
        let action = handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('y')));
        assert!(matches!(action, Action::DeleteMemory(_)));
        drop(dir);
    }

    #[test]
    fn memory_binding_accepts_enter_control_m_and_plain_m() {
        let (dir, session, mut ui) = session();
        for key in [
            plain(KeyCodeMsg::Enter),
            ctrl('m'),
            plain(KeyCodeMsg::Char('m')),
        ] {
            handle_key(&mut ui, &session, &ctrl('v'));
            assert_eq!(handle_key(&mut ui, &session, &key), Action::LoadMemory);
            assert_eq!(ui.mode, Mode::Memory);
            ui.pop_screen();
        }
        drop(dir);
    }

    #[test]
    fn memory_prompt_pops_back_to_the_memory_panel() {
        let (dir, session, mut ui) = session();
        ui.open_memory();
        handle_key(&mut ui, &session, &ctrl('n'));
        assert_eq!(ui.mode, Mode::Prompt);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Esc));
        assert_eq!(ui.mode, Mode::Memory);
        assert!(ui.prompt.is_none());
        drop(dir);
    }

    #[test]
    fn enter_edits_the_selected_memory() {
        let (dir, session, mut ui) = session();
        ui.open_memory();
        ui.memory.docs.push(doc("note", "Note"));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::EditMemory("note".into())
        );
        drop(dir);
    }

    #[test]
    fn c_n_opens_the_project_path_picker() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('n')));
        assert!(matches!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('n'))),
            Action::OpenProjectPicker(_)
        ));
        drop(dir);
    }

    #[test]
    fn path_picker_navigation_actions_and_new_directory_prompt() {
        let (dir, session, mut ui) = session();
        let cwd = dir.path().to_path_buf();
        let child = cwd.join("child");
        ui.open_path_picker(crate::ui::PathPicker::new(cwd.clone(), vec![child.clone()]));
        assert_eq!(ui.mode, Mode::PathPicker);
        assert_eq!(ui.path_picker.as_ref().unwrap().selected, 0);

        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Down));
        assert_eq!(ui.path_picker.as_ref().unwrap().selected, 1);
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::ChooseProjectPath
        );
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Right)),
            Action::EnterPathDir
        );
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Left)),
            Action::PathPickerParent
        );
        assert_eq!(handle_key(&mut ui, &session, &ctrl('d')), Action::None);
        assert!(ui.path_picker.as_ref().unwrap().pending.is_some());
        let delete = handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('y')));
        assert!(matches!(delete, Action::DeleteDirectory(path) if path == child));

        assert_eq!(handle_key(&mut ui, &session, &ctrl('n')), Action::None);
        assert_eq!(ui.mode, Mode::Prompt);
        let prompt = ui.prompt.as_ref().unwrap();
        assert_eq!(prompt.kind, PromptKind::NewDirectory);
        assert_eq!(prompt.target, Some(PromptTarget::NewDirectory(cwd.clone())));
        for ch in "newdir".chars() {
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char(ch)));
        }
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::CreateDirectory {
                parent: cwd,
                name: "newdir".into(),
            }
        );
        drop(dir);
    }

    #[test]
    fn page_keys_move_the_project_switcher() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        assert_eq!(ui.switcher.selected, 1);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageUp));
        assert_eq!(ui.switcher.selected, 0);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageDown));
        assert_eq!(ui.switcher.selected, 1);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageDown));
        assert_eq!(ui.switcher.selected, 1);
        drop(dir);
    }

    #[test]
    fn plain_j_and_k_do_not_navigate_lists() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        ui.switcher.selected = 0;
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('j'))),
            Action::None
        );
        assert_eq!(ui.switcher.selected, 0);
        ui.switcher.selected = 1;
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('k'))),
            Action::None
        );
        assert_eq!(ui.switcher.selected, 1);

        ui.pop_screen();
        ui.open_memory();
        for index in 0..2 {
            ui.memory
                .docs
                .push(doc(&format!("note-{index}"), &format!("Note {index}")));
        }
        ui.memory.selected = 0;
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('j')));
        assert_eq!(ui.memory.selected, 0);
        ui.memory.selected = 1;
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('k')));
        assert_eq!(ui.memory.selected, 1);

        ui.pop_screen();
        ui.open_help();
        ui.help_scroll = 0;
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('j')));
        assert_eq!(ui.help_scroll, 0);
        ui.help_scroll = 1;
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('k')));
        assert_eq!(ui.help_scroll, 1);
        drop(dir);
    }

    #[test]
    fn page_keys_move_the_memory_list_and_ctrl_scrolls_the_preview() {
        let (dir, session, mut ui) = session();
        ui.open_memory();
        for index in 0..12 {
            ui.memory
                .docs
                .push(doc(&format!("note-{index}"), &format!("Note {index}")));
        }
        ui.memory.selected = 0;
        assert!(matches!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageDown)),
            Action::ReadMemory(_)
        ));
        assert_eq!(ui.memory.selected, PAGE_STEP);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageDown));
        assert_eq!(ui.memory.selected, 11);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageUp));
        assert_eq!(ui.memory.selected, 1);

        ui.memory.scroll = 20;
        assert_eq!(handle_key(&mut ui, &session, &ctrl('u')), Action::None);
        assert_eq!(ui.memory.scroll, 10);
        assert_eq!(handle_key(&mut ui, &session, &ctrl('f')), Action::None);
        assert_eq!(ui.memory.scroll, 20);
        drop(dir);
    }

    #[test]
    fn page_keys_move_the_path_picker() {
        let (dir, session, mut ui) = session();
        let cwd = dir.path().to_path_buf();
        let directories = (0..12)
            .map(|index| cwd.join(format!("dir-{index:02}")))
            .collect();
        ui.open_path_picker(crate::ui::PathPicker::new(cwd, directories));
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageDown));
        assert_eq!(ui.path_picker.as_ref().unwrap().selected, PAGE_STEP);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageDown));
        assert_eq!(ui.path_picker.as_ref().unwrap().selected, 12);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::PageUp));
        assert_eq!(ui.path_picker.as_ref().unwrap().selected, 2);
        drop(dir);
    }

    #[test]
    fn c_h_toggles_hidden_directories() {
        let (dir, session, mut ui) = session();
        let cwd = dir.path().to_path_buf();
        let hidden = cwd.join(".hidden");
        let visible = cwd.join("visible");
        ui.open_path_picker(crate::ui::PathPicker::new(
            cwd,
            vec![hidden.clone(), visible.clone()],
        ));
        assert_eq!(ui.path_picker.as_ref().unwrap().entries.len(), 2);

        assert_eq!(handle_key(&mut ui, &session, &ctrl('h')), Action::None);
        let picker = ui.path_picker.as_ref().unwrap();
        assert!(picker.show_hidden);
        assert_eq!(picker.entries.len(), 3);
        assert!(picker.entries.iter().any(|entry| {
            matches!(entry, crate::ui::PathEntry::Directory { path, .. } if path == &hidden)
        }));

        assert_eq!(handle_key(&mut ui, &session, &ctrl('h')), Action::None);
        let picker = ui.path_picker.as_ref().unwrap();
        assert!(!picker.show_hidden);
        assert_eq!(picker.entries.len(), 2);
        assert!(picker.entries.iter().all(|entry| {
            !matches!(entry, crate::ui::PathEntry::Directory { path, .. } if path == &hidden)
        }));

        // A leading dot explicitly reveals hidden matches while toggled off.
        for ch in ".h".chars() {
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char(ch)));
        }
        assert!(
            ui.path_picker
                .as_ref()
                .unwrap()
                .entries
                .iter()
                .any(|entry| {
                    matches!(entry, crate::ui::PathEntry::Directory { path, .. } if path == &hidden)
                })
        );
        assert!(!ui.path_picker.as_ref().unwrap().show_hidden);
        drop(dir);
    }

    #[test]
    fn typing_a_path_in_the_path_picker_selects_it() {
        let (dir, session, mut ui) = session();
        let cwd = dir.path().to_path_buf();
        ui.open_path_picker(crate::ui::PathPicker::new(cwd, Vec::new()));
        for ch in "child".chars() {
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char(ch)));
        }
        assert_eq!(ui.path_picker.as_ref().unwrap().query, "child");
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Backspace));
        assert_eq!(ui.path_picker.as_ref().unwrap().query, "chil");
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('d')));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::ChooseProjectPath
        );

        // Esc clears the typed path before it closes the picker.
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Esc));
        assert_eq!(ui.mode, Mode::PathPicker);
        assert!(ui.path_picker.as_ref().unwrap().query.is_empty());
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Esc));
        assert_eq!(ui.mode, Mode::Normal);
        drop(dir);
    }

    #[test]
    fn typing_live_filters_the_path_picker() {
        let (dir, session, mut ui) = session();
        let cwd = dir.path().to_path_buf();
        let directories = ["alpha", "beta", "child-notes", "delta"]
            .iter()
            .map(|name| cwd.join(name))
            .collect();
        ui.open_path_picker(crate::ui::PathPicker::new(cwd, directories));

        for ch in "chi".chars() {
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char(ch)));
        }
        let picker = ui.path_picker.as_ref().unwrap();
        assert_eq!(picker.query, "chi");
        assert_eq!(picker.entries.len(), 2);
        assert!(matches!(
            &picker.entries[0],
            crate::ui::PathEntry::New { name } if name == "chi"
        ));
        assert!(matches!(
            &picker.entries[1],
            crate::ui::PathEntry::Directory { name, .. } if name == "child-notes"
        ));

        // Arrow navigation operates on the filtered rows without clearing it.
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Down));
        assert_eq!(ui.path_picker.as_ref().unwrap().query, "chi");
        assert_eq!(ui.path_picker.as_ref().unwrap().selected, 1);

        // Right keeps the filter long enough for the server to resolve the
        // highlighted row, then the server clears it after entering the dir.
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Right)),
            Action::EnterPathDir
        );
        assert_eq!(ui.path_picker.as_ref().unwrap().query, "chi");
        assert_eq!(ui.path_picker.as_ref().unwrap().selected, 1);

        // The prefix remains available on this full-screen text screen.
        handle_key(&mut ui, &session, &ctrl('v'));
        assert!(ui.prefix);
        assert_eq!(handle_key(&mut ui, &session, &ctrl('g')), Action::None);
        assert!(!ui.prefix);
        assert_eq!(ui.mode, Mode::PathPicker);

        handle_key(&mut ui, &session, &ctrl('u'));
        let picker = ui.path_picker.as_ref().unwrap();
        assert!(picker.query.is_empty());
        assert_eq!(picker.entries.len(), 5);
        drop(dir);
    }

    #[test]
    fn filtered_name_prefills_the_new_directory_prompt() {
        let (dir, session, mut ui) = session();
        let cwd = dir.path().to_path_buf();
        ui.open_path_picker(crate::ui::PathPicker::new(
            cwd.clone(),
            vec![cwd.join("alpha")],
        ));
        for ch in "newproj".chars() {
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char(ch)));
        }
        assert_eq!(handle_key(&mut ui, &session, &ctrl('n')), Action::None);
        assert_eq!(ui.mode, Mode::Prompt);
        let prompt = ui.prompt.as_ref().unwrap();
        assert_eq!(prompt.kind, PromptKind::NewDirectory);
        assert_eq!(prompt.text(), "newproj");
        assert_eq!(prompt.target, Some(PromptTarget::NewDirectory(cwd)));
        drop(dir);
    }

    #[test]
    fn new_project_name_prompt_returns_create_project() {
        let (dir, session, mut ui) = session();
        let cwd = dir.path().to_path_buf();
        let mut prompt = Prompt::new(PromptKind::NewProjectName, "project name: ", "custom");
        prompt.target = Some(PromptTarget::NewProjectDir(cwd.clone()));
        ui.open_prompt(prompt);
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::CreateProject {
                cwd,
                name: "custom".into(),
            }
        );
        drop(dir);
    }
}
