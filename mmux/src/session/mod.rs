//! The live session: projects, pane layouts, and the PTYs behind them.
//!
//! A session is owned by the daemon and never by a client. Panes keep running
//! (and keep parsing output) while no client is attached.

pub mod layout;
pub mod pane;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ratatui::layout::Rect;
use thiserror::Error;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::config::{DEFAULT_HISTORY, DEFAULT_SHELL, PaneConfig, validate_label};
use crate::integrations::PaneIntegration;
use crate::persistence::{self, LayoutConfig, ProjectRecord, SessionRecord};
use crate::session::layout::{Axis, Direction, Layout, neighbor};
use crate::session::pane::{Pane, PaneSpec};
use crate::theme::Appearance;

const MAX_PANES_PER_PROJECT: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaneId(u64);

impl ProjectId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl PaneId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// One client's independent view into the shared session.
///
/// Projects and panes are shared daemon state; which project and which pane a
/// client looks at is not. Two attached clients can therefore work in
/// different projects — or in different panes of the same project — at the
/// same time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct View {
    pub project: Option<ProjectId>,
    pub focus: Option<PaneId>,
}

impl View {
    pub fn of(project: ProjectId, focus: Option<PaneId>) -> Self {
        Self {
            project: Some(project),
            focus,
        }
    }
}

/// Events produced by background pane threads.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    PaneOutput {
        pane: PaneId,
    },
    PaneStatus {
        pane: PaneId,
    },
    /// A program in a pane asked the terminal to set its clipboard.
    Clipboard {
        pane: PaneId,
        text: String,
    },
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("invalid project name: {0}")]
    InvalidName(String),
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Construction parameters shared by daemon and tests.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub default_size: (u16, u16),
    pub appearance: Appearance,
    pub shell: String,
    pub identity_env: BTreeMap<String, String>,
    pub state_dir: Option<PathBuf>,
    pub history: u32,
}

impl SessionConfig {
    pub fn new(default_size: (u16, u16), state_dir: Option<PathBuf>) -> Self {
        Self {
            default_size,
            appearance: Appearance::default(),
            shell: DEFAULT_SHELL.into(),
            identity_env: BTreeMap::new(),
            state_dir,
            history: DEFAULT_HISTORY,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProjectSummary {
    pub id: ProjectId,
    pub name: String,
    pub cwd: PathBuf,
    pub pane_count: usize,
    pub active: bool,
}

pub struct Project {
    pub id: ProjectId,
    /// Stable identity for persistence and the project archive.
    pub storage_id: Uuid,
    pub name: String,
    pub cwd: PathBuf,
    pub layout: Option<Layout>,
    pub panes: HashMap<PaneId, Arc<Pane>>,
    /// Panes that are still showing the integration selector. They occupy a
    /// leaf in the layout and have no PTY until an integration is chosen.
    pub selectors: HashMap<PaneId, Selector>,
    pub focus: Option<PaneId>,
    /// Full terminal size most recently reported by a client viewing this
    /// project. Panes share one geometry, so the last resize wins.
    pub view_size: (u16, u16),
    /// Render only the focused pane, filling the content area.
    pub monocle: bool,
}

#[derive(Debug, Clone)]
pub struct Selector {
    pub selected: usize,
    config: PaneConfig,
}

impl Selector {
    fn new(config: PaneConfig) -> Self {
        Self {
            selected: 0,
            config,
        }
    }
}

impl Project {
    pub fn summary(&self, active: bool) -> ProjectSummary {
        ProjectSummary {
            id: self.id,
            name: self.name.clone(),
            cwd: self.cwd.clone(),
            pane_count: self.panes.len() + self.selectors.len(),
            active,
        }
    }

    pub fn focus_pane(&self) -> Option<Arc<Pane>> {
        self.focus.and_then(|pane| self.panes.get(&pane).cloned())
    }

    pub fn geometry(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        self.layout
            .as_ref()
            .map(|layout| layout.geometry(area))
            .unwrap_or_default()
    }

    /// Geometry that should be rendered. In monocle mode only the focused
    /// leaf is visible, but it still uses the whole content area.
    pub fn visible_geometry(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        if !self.monocle {
            return self.geometry(area);
        }
        let Some(focus) = self.focus else {
            return Vec::new();
        };
        self.geometry(area)
            .into_iter()
            .filter(|(pane, _)| *pane == focus)
            .map(|(pane, _)| (pane, area))
            .collect()
    }

    pub fn selector(&self, pane: PaneId) -> Option<&Selector> {
        self.selectors.get(&pane)
    }

    fn pane_configs(&self) -> HashMap<PaneId, PaneConfig> {
        let mut configs: HashMap<PaneId, PaneConfig> = self
            .panes
            .iter()
            .map(|(id, pane)| (*id, pane.config().clone()))
            .collect();
        configs.extend(
            self.selectors
                .iter()
                .map(|(id, selector)| (*id, selector.config.clone())),
        );
        configs
    }
}

/// Owns every project and pane. Dropping clients never touches this.
pub struct Session {
    projects: Vec<Project>,
    active: Option<ProjectId>,
    config: SessionConfig,
    events: mpsc::UnboundedSender<SessionEvent>,
    next_project: u64,
    next_pane: u64,
    state_trusted: bool,
}

impl Session {
    pub fn new(config: SessionConfig, events: mpsc::UnboundedSender<SessionEvent>) -> Self {
        Self {
            projects: Vec::new(),
            active: None,
            config,
            events,
            next_project: 1,
            next_pane: 1,
            state_trusted: true,
        }
    }

    /// Restores the persisted session. A damaged state file leaves the session
    /// untrusted so a later save cannot overwrite recoverable data.
    pub fn restore(&mut self) -> usize {
        let Some(state_dir) = self.config.state_dir.clone() else {
            return 0;
        };
        let record = match persistence::load(&state_dir) {
            Ok(Some(record)) => record,
            Ok(None) => return 0,
            Err(err) => {
                self.state_trusted = false;
                tracing::error!(
                    error = %err,
                    state = %state_dir.display(),
                    "could not restore the session; refusing to overwrite it"
                );
                return 0;
            }
        };

        let mut restored = 0;
        for project in record.projects {
            let active = Some(project.id) == record.active;
            match self.spawn_record(project) {
                Ok(id) => {
                    restored += 1;
                    if active {
                        self.active = Some(id);
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "could not restore a saved project; keeping it");
                    self.state_trusted = false;
                }
            }
        }
        if self.active.is_none() {
            self.active = self.projects.first().map(|project| project.id);
        }
        restored
    }

    fn spawn_record(&mut self, record: ProjectRecord) -> Result<ProjectId, SessionError> {
        let cwd = PathBuf::from(&record.cwd);
        let name = if validate_label(&record.name).is_ok() {
            record.name.trim().to_owned()
        } else {
            default_project_name(&cwd)
        };
        self.spawn_project(record.id, name, cwd, &record.layout)
    }

    pub fn create_project(
        &mut self,
        cwd: PathBuf,
        name: Option<String>,
        integration: PaneIntegration,
    ) -> Result<ProjectSummary, SessionError> {
        let name = resolve_project_name(name, &cwd)?;
        if !cwd.is_dir() {
            return Err(SessionError::Conflict(format!(
                "not a directory: {}",
                cwd.display()
            )));
        }
        let layout = LayoutConfig::Leaf {
            pane: integration.create(),
        };
        let id = self.spawn_project(Uuid::new_v4(), name, cwd, &layout)?;
        self.active = Some(id);
        let project = self.project(id).expect("new project exists");
        Ok(project.summary(true))
    }

    pub fn rename_project(
        &mut self,
        id: ProjectId,
        name: &str,
    ) -> Result<ProjectSummary, SessionError> {
        let name = name.trim();
        validate_label(name).map_err(SessionError::InvalidName)?;
        let active = self.active == Some(id);
        let Some(project) = self.project_mut(id) else {
            return Err(SessionError::Conflict("no such project".into()));
        };
        project.name = name.to_owned();
        Ok(project.summary(active))
    }

    fn spawn_project(
        &mut self,
        storage_id: Uuid,
        name: String,
        cwd: PathBuf,
        layout: &LayoutConfig,
    ) -> Result<ProjectId, SessionError> {
        let project_id = ProjectId::new(self.next_project);
        self.next_project += 1;

        // Allocate every pane before spawning anything, so a bad definition
        // cannot leave a half-created project behind.
        let mut configs: HashMap<PaneId, PaneConfig> = HashMap::new();
        let mut next_pane = self.next_pane;
        let layout = Layout::from_config(layout, &mut |config| {
            let pane_id = PaneId::new(next_pane);
            next_pane += 1;
            configs.insert(pane_id, config.clone());
            pane_id
        });
        self.next_pane = next_pane;

        let leaves = layout.as_ref().map(Layout::leaves).unwrap_or_default();
        if leaves.len() > MAX_PANES_PER_PROJECT {
            return Err(SessionError::Other(anyhow::anyhow!(
                "a project may have at most {MAX_PANES_PER_PROJECT} panes"
            )));
        }

        let mut panes = HashMap::new();
        let mut selectors = HashMap::new();
        for pane_id in &leaves {
            let config = configs
                .get(pane_id)
                .cloned()
                .ok_or_else(|| SessionError::Other(anyhow::anyhow!("missing pane config")))?;
            if is_selector_config(&config) {
                selectors.insert(*pane_id, Selector::new(config));
                continue;
            }
            let spec = self.pane_spec(project_id, &name, &cwd, *pane_id, &config);
            panes.insert(
                *pane_id,
                Pane::spawn(
                    *pane_id,
                    spec,
                    self.config.default_size,
                    self.events.clone(),
                ),
            );
        }

        let focus = leaves.first().copied();
        self.projects.push(Project {
            id: project_id,
            storage_id,
            name,
            cwd,
            layout: layout.filter(|_| !leaves.is_empty()),
            panes,
            selectors,
            focus,
            view_size: self.config.default_size,
            monocle: false,
        });
        Ok(project_id)
    }

    fn pane_spec(
        &self,
        project_id: ProjectId,
        name: &str,
        cwd: &Path,
        pane_id: PaneId,
        config: &PaneConfig,
    ) -> PaneSpec {
        let mut config = config.clone();
        if let Some(id) = config.integration.clone() {
            match PaneIntegration::parse(&id) {
                Some(integration) => integration.apply(&mut config),
                None => tracing::warn!(integration = %id, "unknown pane integration"),
            }
        }
        let mut env = self.identity_env(project_id, name, cwd, pane_id, &config);
        env.extend(config.env.clone());
        PaneSpec {
            config,
            env,
            cwd: cwd.to_path_buf(),
            appearance: self.config.appearance,
            shell: self.config.shell.clone(),
            history: self.config.history,
        }
    }

    fn identity_env(
        &self,
        project_id: ProjectId,
        name: &str,
        cwd: &Path,
        pane_id: PaneId,
        config: &PaneConfig,
    ) -> BTreeMap<String, String> {
        let mut env = self.config.identity_env.clone();
        env.insert("MMUX_PROJECT_ID".into(), project_id.get().to_string());
        env.insert("MMUX_PROJECT_NAME".into(), name.to_owned());
        env.insert(
            "MMUX_PROJECT_CWD".into(),
            cwd.to_string_lossy().into_owned(),
        );
        env.insert("MMUX_PANE_ID".into(), pane_id.get().to_string());
        if let Some(session) = session_id_in(&config.command) {
            env.insert("MMUX_SESSION_ID".into(), session);
        }
        if config
            .command
            .first()
            .and_then(|program| Path::new(program).file_name())
            .and_then(|name| name.to_str())
            == Some("pi")
        {
            env.insert("MMUX_AGENT".into(), "pi".into());
        }
        env
    }

    pub fn projects(&self) -> Vec<ProjectSummary> {
        self.projects
            .iter()
            .map(|project| project.summary(Some(project.id) == self.active))
            .collect()
    }

    pub fn project(&self, id: ProjectId) -> Option<&Project> {
        self.projects.iter().find(|project| project.id == id)
    }

    fn project_mut(&mut self, id: ProjectId) -> Option<&mut Project> {
        self.projects.iter_mut().find(|project| project.id == id)
    }

    pub fn active_project(&self) -> Option<&Project> {
        self.view_project(&self.default_view())
    }

    pub fn active_pane(&self) -> Option<Arc<Pane>> {
        self.view_pane(&self.default_view())
    }

    /// The session-level default view: the project most recently opened by any
    /// client, with its last focused pane. New clients start here.
    pub fn default_view(&self) -> View {
        View {
            project: self.active,
            focus: self
                .active
                .and_then(|id| self.project(id))
                .and_then(|project| project.focus),
        }
    }

    /// Resolves a client view against live state. A stale project or focus
    /// (closed pane, archived project) falls back to the session default, so a
    /// client can never render or write to something that no longer exists.
    pub fn resolve(&self, view: &View) -> View {
        let project = view
            .project
            .filter(|id| self.project(*id).is_some())
            .or(self.active)
            .or_else(|| self.projects.first().map(|project| project.id));
        let focus = project.and_then(|id| {
            let project = self.project(id)?;
            if project.monocle {
                // Monocle displays the project's shared focus, so input must
                // resolve to that pane too, even for a client with a stale
                // private focus from before monocle was enabled.
                project.focus.filter(|pane| {
                    project.panes.contains_key(pane) || project.selectors.contains_key(pane)
                })
            } else {
                view.focus
                    .filter(|pane| {
                        project.panes.contains_key(pane) || project.selectors.contains_key(pane)
                    })
                    .or(project.focus)
            }
        });
        View { project, focus }
    }

    pub fn view_project(&self, view: &View) -> Option<&Project> {
        view.project.and_then(|id| self.project(id))
    }

    fn view_project_mut(&mut self, view: &View) -> Option<&mut Project> {
        view.project.and_then(|id| self.project_mut(id))
    }

    pub fn view_pane(&self, view: &View) -> Option<Arc<Pane>> {
        let view = self.resolve(view);
        let project = self.view_project(&view)?;
        view.focus
            .and_then(|pane| project.panes.get(&pane).cloned())
    }

    pub fn view_focused_selector(&self, view: &View) -> Option<PaneId> {
        let view = self.resolve(view);
        let project = self.view_project(&view)?;
        view.focus
            .filter(|pane| project.selectors.contains_key(pane))
    }

    pub fn view_selector_selected(&self, view: &View, pane: PaneId) -> Option<usize> {
        let view = self.resolve(view);
        self.view_project(&view)?
            .selector(pane)
            .map(|selector| selector.selected)
    }

    /// Full terminal size stored for a project; the last client resize wins.
    pub fn project_view_size(&self, id: ProjectId) -> Option<(u16, u16)> {
        self.project(id).map(|project| project.view_size)
    }

    /// Records a client terminal size as the project's size.
    pub fn set_project_view_size(&mut self, id: ProjectId, size: (u16, u16)) -> bool {
        let Some(project) = self.project_mut(id) else {
            return false;
        };
        if project.view_size == size {
            return false;
        }
        project.view_size = size;
        true
    }

    /// The content rect (status bar removed) for a project's recorded size.
    pub fn project_content_area(&self, id: ProjectId) -> Option<Rect> {
        let (rows, cols) = self.project_view_size(id)?;
        Some(content_rect(rows, cols))
    }

    pub fn shell(&self) -> &str {
        &self.config.shell
    }

    pub fn appearance(&self) -> Appearance {
        self.config.appearance
    }

    pub fn switch_project(&mut self, id: ProjectId) -> bool {
        if self.project(id).is_none() {
            return false;
        }
        self.active = Some(id);
        true
    }

    pub fn split_focused(
        &mut self,
        direction: Direction,
        integration: PaneIntegration,
    ) -> Option<PaneId> {
        let mut view = self.default_view();
        self.split_focused_in(&mut view, direction, integration)
    }

    pub fn split_focused_in(
        &mut self,
        view: &mut View,
        direction: Direction,
        integration: PaneIntegration,
    ) -> Option<PaneId> {
        self.split_focused_config_in(view, direction, integration.create())
    }

    fn split_focused_config_in(
        &mut self,
        view: &mut View,
        direction: Direction,
        config: PaneConfig,
    ) -> Option<PaneId> {
        let resolved = self.resolve(view);
        let (project_id, name, cwd, target, pane_count) = {
            let project = self.view_project(&resolved)?;
            (
                project.id,
                project.name.clone(),
                project.cwd.clone(),
                resolved.focus,
                project.panes.len() + project.selectors.len(),
            )
        };
        if pane_count >= MAX_PANES_PER_PROJECT {
            return None;
        }
        let pane_id = PaneId::new(self.next_pane);
        self.next_pane += 1;
        let selector = is_selector_config(&config);
        let pane = (!selector).then(|| {
            let spec = self.pane_spec(project_id, &name, &cwd, pane_id, &config);
            Pane::spawn(
                pane_id,
                spec,
                self.project_view_size(project_id)
                    .unwrap_or(self.config.default_size),
                self.events.clone(),
            )
        });

        let (axis, new_first) = match direction {
            Direction::Up => (Axis::Horizontal, true),
            Direction::Down => (Axis::Horizontal, false),
            Direction::Left => (Axis::Vertical, true),
            Direction::Right => (Axis::Vertical, false),
        };
        let project = self.project_mut(project_id)?;
        match (target, project.layout.as_mut()) {
            (Some(target), Some(layout)) => {
                if !layout.split(target, axis, pane_id, new_first) {
                    if let Some(pane) = pane {
                        pane.kill();
                    }
                    return None;
                }
            }
            _ => {
                // An empty project has no focused leaf; the new pane becomes the root.
                project.layout = Some(Layout::leaf(pane_id));
            }
        }
        match pane {
            Some(pane) => {
                project.panes.insert(pane_id, pane);
            }
            None => {
                project.selectors.insert(pane_id, Selector::new(config));
            }
        }
        project.focus = Some(pane_id);
        *view = View::of(project_id, Some(pane_id));
        Some(pane_id)
    }

    /// Closes the focused pane. The project itself remains, even when empty.
    pub fn close_focused_pane(&mut self) -> bool {
        let mut view = self.default_view();
        self.close_focused_pane_in(&mut view)
    }

    pub fn close_focused_pane_in(&mut self, view: &mut View) -> bool {
        let resolved = self.resolve(view);
        let Some(project_id) = resolved.project else {
            return false;
        };
        let Some(project) = self.project_mut(project_id) else {
            return false;
        };
        let Some(target) = resolved.focus else {
            return false;
        };
        let Some(layout) = project.layout.take() else {
            return false;
        };
        let remaining = layout.remove(target);
        if let Some(pane) = project.panes.remove(&target) {
            pane.terminate();
        } else {
            project.selectors.remove(&target);
        }
        let leaves = remaining.as_ref().map(Layout::leaves).unwrap_or_default();
        let next_focus = leaves.first().copied();
        project.layout = remaining.filter(|_| !leaves.is_empty());
        project.focus = next_focus;
        *view = View::of(project_id, next_focus);
        true
    }

    pub fn toggle_monocle(&mut self) -> bool {
        let view = self.default_view();
        self.toggle_monocle_in(&view)
    }

    pub fn toggle_monocle_in(&mut self, view: &View) -> bool {
        let resolved = self.resolve(view);
        let Some(project) = self.view_project_mut(&resolved) else {
            return false;
        };
        if resolved.focus.is_none() {
            return false;
        }
        // Monocle is a project property, so the pane it shows is the project's
        // last focused pane; both clients viewing the project see the same one.
        project.focus = resolved.focus;
        project.monocle = !project.monocle;
        true
    }

    pub fn focus_direction(&mut self, direction: Direction, area: Rect) -> bool {
        let mut view = self.default_view();
        self.focus_direction_in(&mut view, direction, area)
    }

    pub fn focus_direction_in(
        &mut self,
        view: &mut View,
        direction: Direction,
        area: Rect,
    ) -> bool {
        let resolved = self.resolve(view);
        let Some(project) = self.view_project(&resolved) else {
            return false;
        };
        let Some(current) = resolved.focus else {
            return false;
        };
        let rects = project.geometry(area);
        let Some(next) = neighbor(&rects, current, direction) else {
            return false;
        };
        let project_id = project.id;
        let monocle = project.monocle;
        if let Some(project) = self.project_mut(project_id) {
            project.focus = Some(next);
        }
        // In monocle mode the newly focused pane becomes visible at the full
        // content size, so its PTY needs the matching resize hint.
        if monocle {
            self.resize_project_to(project_id, area);
        }
        *view = View::of(project_id, Some(next));
        true
    }

    pub fn focus_pane(&mut self, pane: PaneId) -> bool {
        let mut view = self.default_view();
        self.focus_pane_in(&mut view, pane)
    }

    pub fn focus_pane_in(&mut self, view: &mut View, pane: PaneId) -> bool {
        let resolved = self.resolve(view);
        let Some(project) = self.view_project(&resolved) else {
            return false;
        };
        if !project.panes.contains_key(&pane) && !project.selectors.contains_key(&pane) {
            return false;
        }
        let project_id = project.id;
        let changed = resolved.focus != Some(pane);
        if let Some(project) = self.project_mut(project_id) {
            project.focus = Some(pane);
        }
        *view = View::of(project_id, Some(pane));
        changed
    }

    pub fn focused_selector(&self) -> Option<PaneId> {
        self.view_focused_selector(&self.default_view())
    }

    pub fn selector_selected(&self, pane: PaneId) -> Option<usize> {
        self.view_selector_selected(&self.default_view(), pane)
    }

    /// Moves the selector highlight within the integration list, clamped.
    pub fn move_selector(&mut self, pane: PaneId, delta: isize) -> bool {
        let view = self.default_view();
        self.move_selector_in(&view, pane, delta)
    }

    pub fn move_selector_in(&mut self, view: &View, pane: PaneId, delta: isize) -> bool {
        let count = PaneIntegration::ALL.len() as isize;
        let resolved = self.resolve(view);
        let Some(selector) = self
            .view_project_mut(&resolved)
            .and_then(|project| project.selectors.get_mut(&pane))
        else {
            return false;
        };
        let next = (selector.selected as isize + delta).clamp(0, count - 1) as usize;
        if next == selector.selected {
            return false;
        }
        selector.selected = next;
        true
    }

    /// Replaces a selector pane with a real pane for `integration`.
    pub fn choose_integration(&mut self, pane: PaneId, integration: PaneIntegration) -> bool {
        let mut view = self.default_view();
        self.choose_integration_in(&mut view, pane, integration)
    }

    pub fn choose_integration_in(
        &mut self,
        view: &mut View,
        pane: PaneId,
        integration: PaneIntegration,
    ) -> bool {
        if integration.is_selector() {
            return false;
        }
        let resolved = self.resolve(view);
        let Some(project) = self.view_project(&resolved) else {
            return false;
        };
        if !project.selectors.contains_key(&pane) {
            return false;
        }
        let project_id = project.id;
        let name = project.name.clone();
        let cwd = project.cwd.clone();
        let config = integration.create();
        let spec = self.pane_spec(project_id, &name, &cwd, pane, &config);
        let size = self
            .project_view_size(project_id)
            .unwrap_or(self.config.default_size);
        let pane_handle = Pane::spawn(pane, spec, size, self.events.clone());
        let Some(project) = self.project_mut(project_id) else {
            pane_handle.kill();
            return false;
        };
        project.selectors.remove(&pane);
        project.panes.insert(pane, pane_handle);
        project.focus = Some(pane);
        *view = View::of(project_id, Some(pane));
        true
    }

    /// Applies `area` to every pane in the active project.
    pub fn resize_active(&mut self, area: Rect) -> bool {
        let Some(project) = self.active else {
            return false;
        };
        self.resize_project_to(project, area)
    }

    /// Applies the project's recorded size to every pane in it.
    pub fn resize_project(&mut self, id: ProjectId) -> bool {
        let Some(area) = self.project_content_area(id) else {
            return false;
        };
        self.resize_project_to(id, area)
    }

    fn resize_project_to(&mut self, id: ProjectId, area: Rect) -> bool {
        let Some(project) = self.project_mut(id) else {
            return false;
        };
        let mut changed = false;
        let geometry = project.visible_geometry(area);
        for (pane_id, rect) in geometry {
            if let Some(pane) = project.panes.get(&pane_id) {
                let size = (rect.height.max(1), rect.width.max(1));
                if pane.size() != size {
                    pane.resize(size.0, size.1);
                    changed = true;
                }
            }
        }
        changed
    }

    fn remove_project(&mut self, id: ProjectId) -> Option<ProjectRecord> {
        let index = self.projects.iter().position(|project| project.id == id)?;
        let project = self.projects.remove(index);
        for pane in project.panes.values() {
            pane.terminate();
        }
        if self.active == Some(id) {
            self.active = self
                .projects
                .get(index)
                .or_else(|| self.projects.last())
                .map(|p| p.id);
        }
        Some(project_record(&project))
    }

    pub fn record(&self) -> SessionRecord {
        SessionRecord {
            active: self
                .active
                .and_then(|id| self.project(id))
                .map(|project| project.storage_id),
            projects: self.projects.iter().map(project_record).collect(),
        }
    }

    /// Saves through the configured state directory. Returns false when
    /// persistence is disabled or the loaded state was untrusted.
    pub fn save(&self) -> bool {
        if !self.state_trusted {
            tracing::warn!("skipping save because the saved state could not be loaded");
            return false;
        }
        let Some(state_dir) = self.config.state_dir.as_ref() else {
            return false;
        };
        match persistence::save(state_dir, &self.record()) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(error = %err, "could not save the session");
                false
            }
        }
    }

    fn state_dir(&self) -> Result<PathBuf, SessionError> {
        self.config
            .state_dir
            .clone()
            .ok_or_else(|| SessionError::Other(anyhow::anyhow!("project persistence is disabled")))
    }

    pub fn archive_project(&mut self, id: ProjectId) -> Result<ProjectRecord, SessionError> {
        let Some(project) = self.project(id) else {
            return Err(SessionError::Conflict("no such project".into()));
        };
        let record = project_record(project);
        let state_dir = self.state_dir()?;
        persistence::archive(&state_dir, &record).map_err(SessionError::Other)?;
        let _ = self.remove_project(id);
        Ok(record)
    }

    pub fn archived_projects(&self) -> Vec<ProjectRecord> {
        let Some(state_dir) = self.config.state_dir.as_ref() else {
            return Vec::new();
        };
        persistence::load_archive(state_dir).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not read archived projects");
            Vec::new()
        })
    }

    pub fn delete_archived(&self, id: Uuid) -> Result<(), SessionError> {
        let state_dir = self.state_dir()?;
        persistence::delete_archived(&state_dir, id).map_err(SessionError::Other)
    }

    /// Restores an archived project and makes it active.
    pub fn restore_archived(&mut self, id: Uuid) -> Result<ProjectSummary, SessionError> {
        if self.projects.iter().any(|project| project.storage_id == id) {
            return Err(SessionError::Conflict("project is already open".into()));
        }
        let Some(state_dir) = self.config.state_dir.clone() else {
            return Err(SessionError::Other(anyhow::anyhow!(
                "project persistence is disabled"
            )));
        };
        let records = persistence::load_archive(&state_dir).map_err(SessionError::Other)?;
        let record = records
            .into_iter()
            .find(|record| record.id == id)
            .ok_or_else(|| SessionError::Conflict(format!("no archived project {id}")))?;
        let project_id = self.spawn_record(record)?;
        self.active = Some(project_id);
        if self.save() {
            let _ = persistence::delete_archived(&state_dir, id);
        }
        let project = self.project(project_id).expect("restored project exists");
        Ok(project.summary(true))
    }

    /// Terminates every pane and waits briefly for clean exits.
    pub fn shutdown(&mut self) {
        self.save();
        let panes: Vec<Arc<Pane>> = self
            .projects
            .iter()
            .flat_map(|project| project.panes.values().cloned())
            .collect();
        for pane in &panes {
            pane.terminate();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1200);
        while std::time::Instant::now() < deadline && panes.iter().any(|pane| pane.is_running()) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for pane in &panes {
            pane.kill();
        }
    }

    /// Whether a pane belongs to the project this view is showing.
    /// Any pane in the session by id, whichever project owns it.
    pub fn find_pane(&self, pane: PaneId) -> Option<Arc<Pane>> {
        self.projects
            .iter()
            .find_map(|project| project.panes.get(&pane).cloned())
    }

    pub fn pane_visible_in(&self, pane: PaneId, view: &View) -> bool {
        self.view_project(&self.resolve(view))
            .is_some_and(|project| project.panes.contains_key(&pane))
    }
}

/// Content area for a full terminal size: everything above the status bar.
pub fn content_rect(rows: u16, cols: u16) -> Rect {
    if rows >= 2 {
        Rect::new(0, 0, cols, rows - 1)
    } else {
        Rect::new(0, 0, cols, rows)
    }
}

fn project_record(project: &Project) -> ProjectRecord {
    let configs = project.pane_configs();
    let layout = project
        .layout
        .as_ref()
        .map(|layout| layout.to_config(&configs))
        .unwrap_or(LayoutConfig::Empty);
    ProjectRecord {
        id: project.storage_id,
        name: project.name.clone(),
        cwd: project.cwd.to_string_lossy().into_owned(),
        layout,
    }
}

fn is_selector_config(config: &PaneConfig) -> bool {
    PaneIntegration::from_config(config).is_some_and(PaneIntegration::is_selector)
}

fn session_id_in(command: &[String]) -> Option<String> {
    command
        .iter()
        .position(|arg| arg == "--session-id")
        .and_then(|index| command.get(index + 1))
        .cloned()
}

fn resolve_project_name(name: Option<String>, cwd: &Path) -> Result<String, SessionError> {
    if let Some(name) = name {
        let name = name.trim();
        if !name.is_empty() {
            validate_label(name).map_err(SessionError::InvalidName)?;
            return Ok(name.to_owned());
        }
    }
    Ok(default_project_name(cwd))
}

pub fn default_project_name(cwd: &Path) -> String {
    let raw = cwd
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("workspace");
    let sanitized: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(80)
        .collect();
    let sanitized = sanitized.trim();
    if sanitized.is_empty() {
        "workspace".to_owned()
    } else {
        sanitized.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn config(state: Option<PathBuf>) -> SessionConfig {
        SessionConfig::new((24, 80), state)
    }

    fn session() -> Session {
        let (events, _) = mpsc::unbounded_channel();
        Session::new(config(None), events)
    }

    fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        predicate()
    }

    #[test]
    fn creates_a_project_and_runs_its_pane() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut session = session();
        let project = session
            .create_project(dir.path().to_path_buf(), None, PaneIntegration::Bash)
            .unwrap();
        assert_eq!(
            project.name,
            dir.path().file_name().unwrap().to_string_lossy()
        );
        assert_eq!(session.projects().len(), 1);
        let pane = session.active_pane().unwrap();
        pane.write_input(b"pwd\n").unwrap();
        assert!(
            wait_for(
                || pane
                    .contents()
                    .contains(&dir.path().to_string_lossy().to_string()),
                Duration::from_secs(5)
            ),
            "contents: {:?}",
            pane.contents()
        );
        session.shutdown();
    }

    #[test]
    fn uses_the_configured_shell_for_new_panes() {
        let dir = tempfile::TempDir::new().unwrap();
        let (events, _) = mpsc::unbounded_channel();
        let mut config = config(None);
        config.shell = "/bin/sh".into();
        let mut session = Session::new(config, events);
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("shell".into()),
                PaneIntegration::Bash,
            )
            .unwrap();
        let pane = session.active_pane().unwrap();
        assert_eq!(pane.config().command, vec!["/bin/sh"]);
        session.shutdown();
    }

    #[test]
    fn unknown_integration_keeps_the_stored_command() {
        let root = tempfile::TempDir::new().unwrap();
        let state = root.path().join("state");
        let cwd = root.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        let record = SessionRecord {
            active: None,
            projects: vec![ProjectRecord {
                id: Uuid::new_v4(),
                name: "custom".into(),
                cwd: cwd.to_string_lossy().into_owned(),
                layout: LayoutConfig::Leaf {
                    pane: PaneConfig {
                        integration: Some("unknown".into()),
                        command: vec!["sh".to_owned(), "-c".to_owned(), "sleep 5".to_owned()],
                        ..Default::default()
                    },
                },
            }],
        };
        persistence::save(&state, &record).unwrap();

        let (events, _) = mpsc::unbounded_channel();
        let mut session = Session::new(config(Some(state)), events);
        assert_eq!(session.restore(), 1);
        let pane = session.active_pane().unwrap();
        assert_eq!(
            pane.config().command,
            vec!["sh".to_owned(), "-c".to_owned(), "sleep 5".to_owned()]
        );
        session.shutdown();
    }

    #[test]
    fn renames_a_project() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut session = session();
        let project = session
            .create_project(
                dir.path().to_path_buf(),
                Some("api".into()),
                PaneIntegration::Bash,
            )
            .unwrap();
        let renamed = session.rename_project(project.id, "renamed").unwrap();
        assert_eq!(renamed.name, "renamed");
        assert_eq!(session.project(project.id).unwrap().name, "renamed");
        assert!(session.rename_project(project.id, "  ").is_err());
        session.shutdown();
    }

    #[test]
    fn splits_close_and_focus_by_direction() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut session = session();
        session
            .create_project(dir.path().to_path_buf(), None, PaneIntegration::Bash)
            .unwrap();
        let first = session.active_project().unwrap().focus.unwrap();
        let right = session
            .split_focused(Direction::Right, PaneIntegration::Bash)
            .unwrap();
        assert_eq!(session.active_project().unwrap().focus, Some(right));
        let down = session
            .split_focused(Direction::Down, PaneIntegration::Bash)
            .unwrap();
        assert_eq!(session.active_project().unwrap().focus, Some(down));

        let area = Rect::new(0, 0, 80, 24);
        assert!(session.focus_direction(Direction::Up, area));
        let focus = session.active_project().unwrap().focus.unwrap();
        assert_ne!(focus, down);
        assert!(session.close_focused_pane());
        assert_eq!(session.active_project().unwrap().panes.len(), 2);
        let _ = first;
        session.shutdown();
    }

    #[test]
    fn monocle_shows_the_focused_pane_and_keeps_focus_navigation() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut session = session();
        session
            .create_project(dir.path().to_path_buf(), None, PaneIntegration::Bash)
            .unwrap();
        let id = session.active_project().unwrap().id;
        let first = session.active_project().unwrap().focus.unwrap();
        let right = session
            .split_focused(Direction::Right, PaneIntegration::Bash)
            .unwrap();
        let area = Rect::new(0, 0, 80, 24);
        let content = session.project_content_area(id).unwrap();
        assert!(session.resize_project(id));
        let tiled = session
            .project(id)
            .unwrap()
            .panes
            .get(&first)
            .unwrap()
            .size();
        assert_ne!(tiled, (content.height, content.width));
        assert_eq!(
            session
                .active_project()
                .unwrap()
                .visible_geometry(area)
                .len(),
            2
        );

        assert!(session.toggle_monocle());
        assert!(session.resize_project(id));
        let visible = session.active_project().unwrap().visible_geometry(area);
        assert_eq!(visible, vec![(right, area)]);
        assert_eq!(
            session
                .project(id)
                .unwrap()
                .panes
                .get(&right)
                .unwrap()
                .size(),
            (content.height, content.width)
        );

        assert!(session.focus_direction(Direction::Left, content));
        assert_eq!(session.active_project().unwrap().focus, Some(first));
        assert_eq!(
            session.active_project().unwrap().visible_geometry(area),
            vec![(first, area)]
        );
        // Switching the monocle pane resizes the newly visible pane so its
        // program gets the resize hint.
        assert_eq!(
            session
                .project(id)
                .unwrap()
                .panes
                .get(&first)
                .unwrap()
                .size(),
            (content.height, content.width)
        );

        assert!(session.toggle_monocle());
        assert!(session.resize_project(id));
        assert_eq!(
            session
                .project(id)
                .unwrap()
                .panes
                .get(&first)
                .unwrap()
                .size(),
            tiled
        );
        assert_eq!(
            session
                .active_project()
                .unwrap()
                .visible_geometry(area)
                .len(),
            2
        );
        session.shutdown();
    }

    #[test]
    fn closing_the_last_pane_leaves_an_empty_project() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut session = session();
        session
            .create_project(dir.path().to_path_buf(), None, PaneIntegration::Bash)
            .unwrap();
        assert!(session.close_focused_pane());
        let project = session.active_project().unwrap();
        assert!(project.panes.is_empty());
        assert!(project.layout.is_none());
        assert!(!session.close_focused_pane());
        session.shutdown();
    }

    #[test]
    fn rejects_a_missing_working_directory() {
        let mut session = session();
        let err = session
            .create_project(
                PathBuf::from("/definitely/missing/mmux"),
                None,
                PaneIntegration::Bash,
            )
            .unwrap_err();
        assert!(matches!(err, SessionError::Conflict(_)));
    }

    #[test]
    fn selectors_hold_layout_until_an_integration_is_chosen() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut session = session();
        session
            .create_project(
                dir.path().to_path_buf(),
                Some("layout".into()),
                PaneIntegration::Select,
            )
            .unwrap();
        let first = session.active_project().unwrap().focus.unwrap();
        assert_eq!(session.focused_selector(), Some(first));
        assert!(session.active_pane().is_none());

        let right = session
            .split_focused(Direction::Right, PaneIntegration::Select)
            .unwrap();
        assert_eq!(session.focused_selector(), Some(right));
        let project = session.active_project().unwrap();
        assert_eq!(project.selectors.len(), 2);
        assert!(project.panes.is_empty());

        // Chainload a real integration into the first selector pane.
        assert!(session.focus_pane(first));
        assert!(session.choose_integration(first, PaneIntegration::Bash));
        let project = session.active_project().unwrap();
        assert_eq!(project.selectors.len(), 1);
        assert_eq!(project.panes.len(), 1);
        assert_eq!(project.focus, Some(first));
        assert!(project.selectors.contains_key(&right));
        assert!(session.active_pane().is_some());
        session.shutdown();
    }

    #[test]
    fn selectors_survive_a_restart_without_starting_a_program() {
        let root = tempfile::TempDir::new().unwrap();
        let state = root.path().join("state");
        let cwd = root.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        let (events, _) = mpsc::unbounded_channel();
        let mut session = Session::new(config(Some(state.clone())), events);
        session
            .create_project(cwd.clone(), Some("layout".into()), PaneIntegration::Select)
            .unwrap();
        session
            .split_focused(Direction::Down, PaneIntegration::Select)
            .unwrap();
        assert!(session.save());
        session.shutdown();

        let (events, _) = mpsc::unbounded_channel();
        let mut restored = Session::new(config(Some(state)), events);
        assert_eq!(restored.restore(), 1);
        let project = restored.active_project().unwrap();
        assert_eq!(project.selectors.len(), 2);
        assert!(project.panes.is_empty());
        assert!(restored.focused_selector().is_some());
        restored.shutdown();
    }

    #[test]
    fn persists_and_restores_projects_and_focus() {
        let root = tempfile::TempDir::new().unwrap();
        let state = root.path().join("state");
        let cwd = root.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        let (events, _) = mpsc::unbounded_channel();
        let mut session = Session::new(config(Some(state.clone())), events);
        let first = session
            .create_project(cwd.clone(), Some("api".into()), PaneIntegration::Bash)
            .unwrap();
        session
            .split_focused(Direction::Right, PaneIntegration::Bash)
            .unwrap();
        let second = session
            .create_project(cwd.clone(), Some("web".into()), PaneIntegration::Bash)
            .unwrap();
        session.switch_project(first.id);
        assert!(session.save());
        session.shutdown();

        let (events, _) = mpsc::unbounded_channel();
        let mut restored = Session::new(config(Some(state)), events);
        assert_eq!(restored.restore(), 2);
        assert_eq!(
            restored
                .projects()
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["api", "web"]
        );
        assert_eq!(
            restored.active_project().map(|project| project.id),
            Some(restored.projects()[0].id)
        );
        assert_eq!(restored.active_project().unwrap().panes.len(), 2);
        let _ = second;
        restored.shutdown();
    }

    #[test]
    fn empty_projects_persist_and_can_be_reopened() {
        let root = tempfile::TempDir::new().unwrap();
        let state = root.path().join("state");
        let cwd = root.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        let (events, _) = mpsc::unbounded_channel();
        let mut session = Session::new(config(Some(state.clone())), events);
        session
            .create_project(cwd, Some("empty".into()), PaneIntegration::Bash)
            .unwrap();
        assert!(session.close_focused_pane());
        assert!(session.active_project().unwrap().panes.is_empty());
        assert!(session.save());
        session.shutdown();

        let (events, _) = mpsc::unbounded_channel();
        let mut restored = Session::new(config(Some(state)), events);
        assert_eq!(restored.restore(), 1);
        let project = restored
            .projects()
            .into_iter()
            .find(|candidate| candidate.name == "empty")
            .unwrap();
        restored.switch_project(project.id);
        assert!(restored.active_project().unwrap().panes.is_empty());
        assert!(
            restored
                .split_focused(Direction::Down, PaneIntegration::Bash)
                .is_some()
        );
        assert_eq!(restored.active_project().unwrap().panes.len(), 1);
        restored.shutdown();
    }

    #[test]
    fn archives_and_restores_a_project() {
        let root = tempfile::TempDir::new().unwrap();
        let state = root.path().join("state");
        let cwd = root.path().join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        let (events, _) = mpsc::unbounded_channel();
        let mut session = Session::new(config(Some(state.clone())), events);
        let project = session
            .create_project(cwd, Some("api".into()), PaneIntegration::Bash)
            .unwrap();
        let runtime_id = project.id;
        let record = session.archive_project(runtime_id).unwrap();
        assert!(session.projects().is_empty());
        assert_eq!(session.archived_projects().len(), 1);

        let restored = session.restore_archived(record.id).unwrap();
        assert_eq!(restored.name, "api");
        assert!(session.archived_projects().is_empty());
        assert_eq!(session.projects().len(), 1);
        session.shutdown();
    }

    #[test]
    fn two_views_work_in_different_projects_at_once() {
        let root = tempfile::TempDir::new().unwrap();
        let alpha_dir = root.path().join("alpha");
        let beta_dir = root.path().join("beta");
        std::fs::create_dir_all(&alpha_dir).unwrap();
        std::fs::create_dir_all(&beta_dir).unwrap();
        let mut session = session();
        let alpha = session
            .create_project(alpha_dir, Some("alpha".into()), PaneIntegration::Bash)
            .unwrap();
        let beta = session
            .create_project(beta_dir, Some("beta".into()), PaneIntegration::Bash)
            .unwrap();

        // Two clients, two projects.
        let mut one = View::of(alpha.id, session.project(alpha.id).unwrap().focus);
        let two = View::of(beta.id, session.project(beta.id).unwrap().focus);
        assert_ne!(one.project, two.project);

        // Splitting in one view only changes that view's project.
        assert!(
            session
                .split_focused_in(&mut one, Direction::Down, PaneIntegration::Bash)
                .is_some()
        );
        assert_eq!(session.project(alpha.id).unwrap().panes.len(), 2);
        assert_eq!(session.project(beta.id).unwrap().panes.len(), 1);

        // Two clients may also focus different panes of the same project.
        let one_focus = session.resolve(&one).focus;
        let first_leaf = session
            .project(alpha.id)
            .unwrap()
            .layout
            .as_ref()
            .unwrap()
            .leaves()[0];
        assert_ne!(Some(first_leaf), one_focus);
        let mut other = View::of(alpha.id, one_focus);
        assert!(session.focus_pane_in(&mut other, first_leaf));
        assert_eq!(session.resolve(&one).focus, one_focus);
        assert_eq!(session.resolve(&other).focus, Some(first_leaf));

        // Monocle is project-wide: a client cannot type into its hidden,
        // privately focused pane while another pane is on screen.
        assert!(session.toggle_monocle_in(&one));
        assert_eq!(session.resolve(&one).focus, one_focus);
        assert_eq!(session.resolve(&other).focus, one_focus);
        assert_eq!(session.view_pane(&other).unwrap().id(), one_focus.unwrap());
        session.shutdown();
    }

    #[test]
    fn a_project_keeps_the_most_recent_client_size() {
        let root = tempfile::TempDir::new().unwrap();
        let alpha_dir = root.path().join("alpha");
        let beta_dir = root.path().join("beta");
        std::fs::create_dir_all(&alpha_dir).unwrap();
        std::fs::create_dir_all(&beta_dir).unwrap();
        let mut session = session();
        let alpha = session
            .create_project(alpha_dir, Some("alpha".into()), PaneIntegration::Bash)
            .unwrap();
        let beta = session
            .create_project(beta_dir, Some("beta".into()), PaneIntegration::Bash)
            .unwrap();
        let alpha_pane = session
            .project(alpha.id)
            .unwrap()
            .panes
            .values()
            .next()
            .unwrap()
            .clone();

        // Each project keeps the size of the client that resized it last.
        assert!(session.set_project_view_size(alpha.id, (20, 60)));
        assert!(session.resize_project(alpha.id));
        assert!(session.set_project_view_size(beta.id, (30, 90)));
        assert!(session.resize_project(beta.id));
        assert_eq!(alpha_pane.size(), (19, 60));
        assert_eq!(session.project_view_size(beta.id), Some((30, 90)));

        // A later resize of the same project wins over the earlier one.
        assert!(session.set_project_view_size(alpha.id, (40, 100)));
        assert!(session.resize_project(alpha.id));
        assert_eq!(alpha_pane.size(), (39, 100));
        assert!(!session.set_project_view_size(alpha.id, (40, 100)));
        session.shutdown();
    }
}
