//! Keyboard handling. UI code returns an [`Action`]; the server performs the
//! side effects. This keeps key bindings testable without spawning PTYs.

use uuid::Uuid;

use crate::integrations::PaneIntegration;
use crate::protocol::{KeyCodeMsg, KeyEventMsg};
use crate::session::layout::Direction;
use crate::session::{ProjectId, Session};
use crate::ui::{
    Mode, PaneRequest, Pending, PendingAction, Prompt, PromptKind, PromptTarget, UiState,
    archived_project_visible, project_visible,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    /// Write these bytes to the focused pane.
    Forward(Vec<u8>),
    CloseClient,
    ClosePane,
    Focus(Direction),
    SwitchProject(ProjectId),
    BeginCreateProject(String),
    OpenPane {
        request: PaneRequest,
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
    // The prefix is global to pane views, the project screen, and memory.
    if matches!(
        ui.mode,
        Mode::Normal | Mode::Projects | Mode::Memory | Mode::Integrations
    ) && !ui.switcher.filter_editing
        && !ui.memory.filter_editing
        && is_control(key, 'v')
    {
        ui.prefix = true;
        return Action::None;
    }
    match ui.mode {
        Mode::Normal => handle_normal(ui, key),
        Mode::Projects => handle_projects(ui, session, key),
        Mode::Memory => handle_memory(ui, key),
        Mode::Help => handle_help(ui, key),
        Mode::Prompt => handle_prompt(ui, key),
        Mode::Integrations => handle_integrations(ui, key),
    }
}

fn handle_normal(_ui: &mut UiState, key: &KeyEventMsg) -> Action {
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
    if is_control(key, '2') || is_plain_char(key, '2') {
        ui.open_pane_picker(PaneRequest::Split(Direction::Down));
        return Action::None;
    }
    if is_control(key, '3') || is_plain_char(key, '3') {
        ui.open_pane_picker(PaneRequest::Split(Direction::Right));
        return Action::None;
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
    if let Some(pending) = ui.switcher.pending.clone() {
        if is_control(key, 'g') || matches!(key.code, KeyCodeMsg::Esc) {
            ui.switcher.pending = None;
            return Action::None;
        }
        if is_plain_char(key, 'y') {
            ui.switcher.pending = None;
            return match pending.action {
                PendingAction::ArchiveProject(id) => Action::ArchiveProject(id),
                PendingAction::RestoreProject(id) => Action::RestoreProject(id),
                PendingAction::DeleteProject(id) => Action::DeleteProject(id),
                _ => Action::None,
            };
        }
        if is_plain_char(key, 'n') {
            ui.switcher.pending = None;
        }
        return Action::None;
    }

    if ui.switcher.filter_editing {
        if is_control(key, 'g') {
            ui.switcher.filter.clear();
            ui.switcher.filter_editing = false;
            ui.switcher.selected = 0;
            return Action::None;
        }
        if matches!(key.code, KeyCodeMsg::Enter) {
            ui.switcher.filter_editing = false;
            return Action::None;
        }
        if matches!(key.code, KeyCodeMsg::Backspace) {
            ui.switcher.filter.pop();
            ui.switcher.selected = 0;
            return Action::None;
        }
        if let KeyCodeMsg::Char(ch) = key.code
            && !key.modifiers.control
            && !key.modifiers.alt
        {
            ui.switcher.filter.push(ch);
            ui.switcher.selected = 0;
        }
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
        ui.open_prompt(Prompt::new(
            PromptKind::NewProject,
            "new project: ",
            default_dir(ui, session),
        ));
        return Action::None;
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

    if is_control(key, 'k') {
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

    match key.code {
        KeyCodeMsg::Up | KeyCodeMsg::Char('k') => {
            ui.switcher.selected = ui.switcher.selected.saturating_sub(1);
        }
        KeyCodeMsg::Down | KeyCodeMsg::Char('j') => {
            ui.switcher.selected = (ui.switcher.selected + 1).min(count - 1);
        }
        KeyCodeMsg::Enter => {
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
        _ => {}
    }
    Action::None
}

fn handle_memory(ui: &mut UiState, key: &KeyEventMsg) -> Action {
    if let Some(pending) = ui.memory.pending.clone() {
        if is_control(key, 'g') || matches!(key.code, KeyCodeMsg::Esc) {
            ui.memory.pending = None;
            return Action::None;
        }
        if is_plain_char(key, 'y') {
            ui.memory.pending = None;
            return match pending.action {
                PendingAction::ArchiveMemory(slug) => Action::ArchiveMemory(slug),
                PendingAction::RestoreMemory(id) => Action::RestoreMemory(id),
                PendingAction::DeleteMemory(id) => Action::DeleteMemory(id),
                _ => Action::None,
            };
        }
        if is_plain_char(key, 'n') {
            ui.memory.pending = None;
        }
        return Action::None;
    }

    if ui.memory.filter_editing {
        if is_control(key, 'g') {
            ui.memory.filter.clear();
            ui.memory.filter_editing = false;
            ui.memory.selected = 0;
        } else if matches!(key.code, KeyCodeMsg::Enter) {
            ui.memory.filter_editing = false;
            return Action::None;
        } else if matches!(key.code, KeyCodeMsg::Backspace) {
            ui.memory.filter.pop();
            ui.memory.selected = 0;
        } else if let KeyCodeMsg::Char(ch) = key.code
            && !key.modifiers.control
            && !key.modifiers.alt
        {
            ui.memory.filter.push(ch);
            ui.memory.selected = 0;
        } else {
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

    let live: Vec<(String, String)> = ui
        .visible_docs()
        .iter()
        .map(|doc| (doc.slug.clone(), doc.title.clone()))
        .collect();
    let archived: Vec<(String, String)> = ui
        .visible_archived_docs()
        .iter()
        .map(|doc| (doc.id.clone(), doc.title.clone()))
        .collect();
    let count = if ui.memory.archived {
        archived.len()
    } else {
        live.len()
    };
    if count == 0 {
        ui.memory.selected = 0;
        return Action::None;
    }
    ui.memory.selected = ui.memory.selected.min(count - 1);

    if is_control(key, 'k') {
        if ui.memory.archived {
            if let Some((id, title)) = archived.get(ui.memory.selected) {
                ui.memory.pending = Some(Pending {
                    action: PendingAction::DeleteMemory(id.clone()),
                    label: title.clone(),
                });
            }
        } else if let Some((slug, title)) = live.get(ui.memory.selected) {
            ui.memory.pending = Some(Pending {
                action: PendingAction::ArchiveMemory(slug.clone()),
                label: title.clone(),
            });
        }
        return Action::None;
    }

    if is_control(key, 'r') {
        if !ui.memory.archived
            && let Some((slug, title)) = live.get(ui.memory.selected)
        {
            ui.open_prompt(Prompt::rename(
                PromptKind::RenameMemory,
                PromptTarget::Memory(slug.clone()),
                "rename memory: ",
                title.clone(),
            ));
        }
        return Action::None;
    }

    let mut read = false;
    match key.code {
        KeyCodeMsg::Up | KeyCodeMsg::Char('k') => {
            ui.memory.selected = ui.memory.selected.saturating_sub(1);
            read = true;
        }
        KeyCodeMsg::Down | KeyCodeMsg::Char('j') => {
            ui.memory.selected = (ui.memory.selected + 1).min(count - 1);
            read = true;
        }
        KeyCodeMsg::PageUp => ui.memory.scroll = ui.memory.scroll.saturating_sub(10),
        KeyCodeMsg::PageDown => ui.memory.scroll = ui.memory.scroll.saturating_add(10),
        KeyCodeMsg::Enter => {
            if ui.memory.archived {
                if let Some((id, title)) = archived.get(ui.memory.selected) {
                    ui.memory.pending = Some(Pending {
                        action: PendingAction::RestoreMemory(id.clone()),
                        label: title.clone(),
                    });
                }
                return Action::None;
            }
            if let Some((slug, _)) = live.get(ui.memory.selected) {
                ui.memory.scroll = 0;
                return Action::EditMemory(slug.clone());
            }
            return Action::None;
        }
        _ => {}
    }
    if read
        && !ui.memory.archived
        && let Some((slug, _)) = live.get(ui.memory.selected)
    {
        ui.memory.scroll = 0;
        return Action::ReadMemory(slug.clone());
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
        KeyCodeMsg::Up | KeyCodeMsg::Char('k') => {
            ui.help_scroll = ui.help_scroll.saturating_sub(1);
        }
        KeyCodeMsg::Down | KeyCodeMsg::Char('j') => {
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

fn handle_integrations(ui: &mut UiState, key: &KeyEventMsg) -> Action {
    if is_control(key, 'g') || matches!(key.code, KeyCodeMsg::Esc) {
        ui.pop_screen();
        return Action::None;
    }
    let count = PaneIntegration::ALL.len();
    if matches!(key.code, KeyCodeMsg::Up) || is_plain_char(key, 'k') {
        if let Some(picker) = ui.pane_picker.as_mut() {
            picker.selected = picker.selected.saturating_sub(1);
        }
        return Action::None;
    }
    if matches!(key.code, KeyCodeMsg::Down) || is_plain_char(key, 'j') {
        if let Some(picker) = ui.pane_picker.as_mut() {
            picker.selected = (picker.selected + 1).min(count - 1);
        }
        return Action::None;
    }
    if matches!(key.code, KeyCodeMsg::Enter) {
        let Some(picker) = ui.pane_picker.take() else {
            ui.pop_screen();
            return Action::None;
        };
        let integration = PaneIntegration::ALL[picker.selected.min(count - 1)];
        ui.pop_screen();
        return Action::OpenPane {
            request: picker.request,
            integration,
        };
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
                PromptKind::NewProject => Action::BeginCreateProject(value),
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

fn default_dir(ui: &UiState, session: &Session) -> String {
    session
        .active_project()
        .map(|project| project.cwd.to_string_lossy().into_owned())
        .unwrap_or_else(|| ui.default_project_dir.to_string_lossy().into_owned())
}

fn show_projects(ui: &mut UiState, session: &Session) {
    let projects = session.projects();
    let active = projects.iter().position(|project| project.active);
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
    fn canceling_the_project_prompt_returns_to_projects() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        assert_eq!(ui.mode, Mode::Projects);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('n')));
        assert_eq!(ui.mode, Mode::Prompt);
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
        ui.memory.docs.push(crate::memory::DocSummary {
            slug: "note".into(),
            title: "Note".into(),
            kind: crate::memory::DocKind::Note,
            tags: Vec::new(),
            created: "2026-01-01T00:00:00Z".into(),
            updated: "2026-01-01T00:00:00Z".into(),
            author: "user".into(),
        });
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
    fn pane_picker_navigation_and_cancel() {
        let (dir, session, mut ui) = session();
        ui.open_pane_picker(PaneRequest::Split(Direction::Down));
        assert_eq!(ui.mode, Mode::Integrations);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Down));
        assert_eq!(ui.pane_picker.as_ref().unwrap().selected, 1);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Down));
        assert_eq!(ui.pane_picker.as_ref().unwrap().selected, 2);
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Down));
        assert_eq!(ui.pane_picker.as_ref().unwrap().selected, 2);
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::OpenPane {
                request: PaneRequest::Split(Direction::Down),
                integration: PaneIntegration::Emacs,
            }
        );
        assert_eq!(ui.mode, Mode::Normal);

        ui.open_pane_picker(PaneRequest::Split(Direction::Right));
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Esc));
        assert_eq!(ui.mode, Mode::Normal);
        assert!(ui.pane_picker.is_none());

        ui.open_pane_picker(PaneRequest::Split(Direction::Down));
        handle_key(&mut ui, &session, &ctrl('v'));
        assert!(ui.prefix);
        assert_eq!(
            handle_key(&mut ui, &session, &ctrl('d')),
            Action::CloseClient
        );
        drop(dir);
    }

    #[test]
    fn split_and_focus_bindings() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('2'))),
            Action::None
        );
        assert_eq!(ui.mode, Mode::Integrations);
        assert_eq!(
            ui.pane_picker.as_ref().unwrap().request,
            PaneRequest::Split(Direction::Down)
        );
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::OpenPane {
                request: PaneRequest::Split(Direction::Down),
                integration: PaneIntegration::Bash,
            }
        );
        assert_eq!(ui.mode, Mode::Normal);

        handle_key(&mut ui, &session, &ctrl('v'));
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('3'))),
            Action::None
        );
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::OpenPane {
                request: PaneRequest::Split(Direction::Right),
                integration: PaneIntegration::Bash,
            }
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
    fn c_k_starts_an_archive_confirmation() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        assert_eq!(handle_key(&mut ui, &session, &ctrl('k')), Action::None);
        assert!(ui.switcher.pending.is_some());
        let action = handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('n')));
        assert_eq!(action, Action::None);
        assert!(ui.switcher.pending.is_none());
        drop(dir);
    }

    #[test]
    fn c_k_in_archive_confirms_permanent_delete() {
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
        handle_key(&mut ui, &session, &ctrl('k'));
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
        handle_key(&mut ui, &session, &ctrl('k'));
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
            ui.close_overlay();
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
        ui.memory.docs.push(crate::memory::DocSummary {
            slug: "note".into(),
            title: "Note".into(),
            kind: crate::memory::DocKind::Note,
            tags: Vec::new(),
            created: "2026-01-01T00:00:00Z".into(),
            updated: "2026-01-01T00:00:00Z".into(),
            author: "user".into(),
        });
        assert_eq!(
            handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter)),
            Action::EditMemory("note".into())
        );
        drop(dir);
    }

    #[test]
    fn prompt_accepts_a_directory() {
        let (dir, session, mut ui) = session();
        handle_key(&mut ui, &session, &ctrl('v'));
        handle_key(&mut ui, &session, &ctrl('t'));
        handle_key(&mut ui, &session, &plain(KeyCodeMsg::Char('n')));
        assert_eq!(ui.mode, Mode::Prompt);
        let action = handle_key(&mut ui, &session, &plain(KeyCodeMsg::Enter));
        assert!(matches!(action, Action::BeginCreateProject(_)));
        drop(dir);
    }
}
