//! The daemon-side event loop: accept clients, apply input, and stream
//! per-client terminal redraws. Each client has its own screen while the
//! session below it (projects and panes) is shared.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ratatui::layout::Rect;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::integrations;
use crate::integrations::PaneIntegration;
use crate::memory::{Author, DocKind, Filters, Memory, NewDoc, Update, Workspace};
use crate::protocol::{
    ClientMessage, MouseButton, MouseEventMsg, MouseKind, PROTOCOL_VERSION, ServerMessage,
    write_message,
};
use crate::session::layout::Direction;
use crate::session::pane::{LinePos, Pane, WheelRoute};
use crate::session::{PaneId, ProjectId, Session, SessionEvent, View, default_project_name};
mod tty;

use crate::ui::{
    self, Action, ArchivedProjectItem, Mode, PathPicker, Prompt, PromptKind, PromptTarget,
    Selection, UiState, input::handle_key,
};
use tty::Tty;

type ClientId = u64;
type Outbound = mpsc::UnboundedSender<ServerMessage>;

/// Lines one wheel notch moves, the usual terminal default.
const WHEEL_LINES: u8 = 3;

/// Events from client connection tasks.
#[derive(Debug)]
enum ControlEvent {
    Ready {
        id: ClientId,
        rows: u16,
        cols: u16,
        tx: Outbound,
    },
    Key {
        id: ClientId,
        key: crate::protocol::KeyEventMsg,
    },
    Paste {
        id: ClientId,
        text: String,
    },
    Resize {
        id: ClientId,
        rows: u16,
        cols: u16,
    },
    Mouse {
        id: ClientId,
        mouse: MouseEventMsg,
    },
    Gone {
        id: ClientId,
    },
}

struct Client {
    rows: u16,
    cols: u16,
    tx: Outbound,
    tty: Tty,
    needs_redraw: bool,
    drag_pane: Option<PaneId>,
    /// Each client has its own screen (project selector, help, memory, panes)
    /// while the session below it is shared.
    ui: UiState,
}

pub struct Server {
    session: Session,
    clients: HashMap<ClientId, Client>,
    next_client: ClientId,
    control_tx: mpsc::UnboundedSender<ControlEvent>,
    control_rx: Option<mpsc::UnboundedReceiver<ControlEvent>>,
    memory: Option<Arc<Memory>>,
    editor: PaneIntegration,
    workspace_root: PathBuf,
    integration_warning: Option<String>,
    /// Memory document count per project, for the status bar of whichever
    /// project a client is looking at.
    memory_counts: HashMap<ProjectId, usize>,
    /// Text of the last selection, shared by every client so a copy in one
    /// client can be pasted from another.
    kill: String,
    dirty: bool,
}

impl Server {
    pub fn new(
        session: Session,
        config: Arc<Config>,
        workspace_root: PathBuf,
        memory: Option<Arc<Memory>>,
    ) -> Self {
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let integration_warning = integrations::check_all(&config)
            .into_iter()
            .find_map(|status| status.readiness.message());
        let editor = PaneIntegration::parse(&config.memory.editor)
            .filter(|integration| integration.can_edit_files())
            .unwrap_or(PaneIntegration::Emacs);
        let mut server = Self {
            session,
            clients: HashMap::new(),
            next_client: 1,
            control_tx,
            control_rx: Some(control_rx),
            memory,
            editor,
            workspace_root,
            integration_warning,
            memory_counts: HashMap::new(),
            kill: String::new(),
            dirty: true,
        };
        server.refresh_memory_counts();
        server
    }

    /// Runs until SIGINT/SIGTERM, then saves and stops every pane.
    pub async fn run(
        mut self,
        listener: UnixListener,
        mut session_events: mpsc::UnboundedReceiver<SessionEvent>,
    ) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut shutdown = Box::pin(shutdown_signal());
        // Take the control receiver out of `self` so the select futures
        // borrow locals, leaving `self` available inside each branch.
        let mut control_rx = self.control_rx.take().expect("server run is called once");

        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => self.accept(stream),
                    Err(err) => tracing::warn!(error = %err, "could not accept a client"),
                },
                event = control_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_control(event);
                    }
                }
                event = session_events.recv() => {
                    if let Some(event) = event {
                        self.handle_session(event);
                    }
                }
                _ = ticker.tick() => self.tick(),
            }
            self.drain(&mut control_rx, &mut session_events);
            self.render();
        }

        tracing::info!("shutting down; terminating panes");
        self.session.shutdown();
        Ok(())
    }

    fn accept(&mut self, stream: UnixStream) {
        let id = self.next_client;
        self.next_client += 1;
        let control_tx = self.control_tx.clone();
        tokio::spawn(async move {
            connection(stream, id, control_tx).await;
        });
    }

    fn drain(
        &mut self,
        control_rx: &mut mpsc::UnboundedReceiver<ControlEvent>,
        session_events: &mut mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        while let Ok(event) = control_rx.try_recv() {
            self.handle_control(event);
        }
        while let Ok(event) = session_events.try_recv() {
            self.handle_session(event);
        }
    }

    fn handle_control(&mut self, event: ControlEvent) {
        match event {
            ControlEvent::Ready { id, rows, cols, tx } => {
                let mut ui = UiState::new(self.workspace_root.clone());
                let projects = self.session.projects();
                let active = projects.iter().position(|project| project.active);
                ui.start_projects(active, projects.len());
                ui.view = self.session.default_view();
                self.clients.insert(
                    id,
                    Client {
                        rows: clamp_rows(rows),
                        cols: clamp_cols(cols),
                        tx,
                        tty: Tty::default(),
                        needs_redraw: true,
                        drag_pane: None,
                        ui,
                    },
                );
                self.dirty = true;
            }
            ControlEvent::Key { id, key } => {
                let Some(client) = self.clients.get_mut(&id) else {
                    return;
                };
                let action = handle_key(&mut client.ui, &self.session, &key);
                self.apply_action(id, action);
                self.dirty = true;
            }
            ControlEvent::Paste { id, text } => {
                let Some(mode) = self.clients.get(&id).map(|client| client.ui.mode) else {
                    return;
                };
                match mode {
                    Mode::Normal => {
                        let view = self.view(id);
                        if let Some(pane) = self.session.view_pane(&view) {
                            self.paste(&pane, &text);
                        }
                    }
                    Mode::Prompt => {
                        if let Some(client) = self.clients.get_mut(&id)
                            && let Some(prompt) = client.ui.prompt.as_mut()
                        {
                            for ch in text.chars().filter(|ch| !ch.is_control()) {
                                prompt.insert(ch);
                            }
                        }
                        self.dirty = true;
                    }
                    Mode::Projects | Mode::PathPicker | Mode::Memory | Mode::Help => {}
                }
            }
            ControlEvent::Resize { id, rows, cols } => {
                if let Some(client) = self.clients.get_mut(&id) {
                    client.rows = clamp_rows(rows);
                    client.cols = clamp_cols(cols);
                    client.needs_redraw = true;
                    client.tty = Tty::default();
                }
                // The viewed project takes the new size; the most recent
                // resize wins over any other client looking at it.
                self.resize_client_project(id);
                self.dirty = true;
            }
            ControlEvent::Gone { id } => {
                self.clients.remove(&id);
                self.dirty = true;
            }
            ControlEvent::Mouse { id, mouse } => self.handle_mouse(id, mouse),
        }
    }

    /// This client's resolved view. A client that has not chosen a project
    /// follows the session default, which keeps single-client semantics.
    fn view(&self, id: ClientId) -> View {
        self.clients
            .get(&id)
            .map(|client| self.session.resolve(&client.ui.view))
            .unwrap_or_default()
    }

    fn set_view(&mut self, id: ClientId, view: View) {
        if let Some(client) = self.clients.get_mut(&id) {
            if client.ui.view != view {
                // The selection belongs to the pane it was made in, and
                // switching projects or focus leaves it behind.
                client.ui.selection = None;
            }
            client.ui.view = view;
        }
    }

    /// Records this client's terminal size as its project's size and applies
    /// it to that project's panes. Other clients viewing the same project see
    /// the same geometry, clipped or padded to their own terminal.
    fn resize_client_project(&mut self, id: ClientId) -> bool {
        let Some(client) = self.clients.get(&id) else {
            return false;
        };
        let size = (client.rows, client.cols);
        let Some(project) = self.session.resolve(&client.ui.view).project else {
            return false;
        };
        self.session.set_project_view_size(project, size);
        self.session.resize_project(project)
    }

    /// Reapplies `view`'s project size after this client changed its layout.
    fn resize_view(&mut self, view: &View) {
        if let Some(project) = view.project {
            self.session.resize_project(project);
        }
    }

    fn handle_session(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::PaneOutput { pane } | SessionEvent::PaneStatus { pane } => {
                // Repaint when any attached client can see the pane's project.
                let visible = self
                    .clients
                    .values()
                    .any(|client| self.session.pane_visible_in(pane, &client.ui.view));
                if visible {
                    self.dirty = true;
                }
            }
            SessionEvent::Clipboard { pane, text } => {
                // A program in a pane copied text. Every client looking at that
                // project gets the OSC 52 write, so the copy lands on the
                // terminal the user is actually sitting in - including an SSH
                // session, where no local clipboard program exists.
                let clients: Vec<ClientId> = self
                    .clients
                    .iter()
                    .filter(|(_, client)| self.session.pane_visible_in(pane, &client.ui.view))
                    .map(|(id, _)| *id)
                    .collect();
                for id in clients {
                    if let Some(client) = self.clients.get(&id) {
                        let _ = client
                            .tx
                            .send(ServerMessage::Clipboard { text: text.clone() });
                    }
                }
            }
        }
    }

    fn handle_mouse(&mut self, id: ClientId, mouse: MouseEventMsg) {
        let Some((project_id, rects)) = self.mouse_geometry(id) else {
            return;
        };
        let target = pane_at(&rects, mouse.column, mouse.row);
        if matches!(mouse.kind, MouseKind::ScrollUp | MouseKind::ScrollDown) {
            let Some((pane_id, rect)) = target else {
                return;
            };
            let Some(pane) = self.pane_arc(project_id, pane_id) else {
                return;
            };
            self.wheel(&pane, rect, &mouse);
            return;
        }
        let Some((pane_id, rect)) = self.click_target(id, &mouse, &rects, target) else {
            return;
        };
        let Some(pane) = self.pane_arc(project_id, pane_id) else {
            return;
        };
        // A program that tracks the mouse owns the gesture; in a shell or any
        // other line-oriented program the same drag selects text instead.
        if pane.reports_sgr_mouse() {
            self.report_mouse(&pane, rect, &mouse);
        } else {
            self.select_text(id, &pane, rect, &mouse);
        }
    }

    /// Left-button selection in a pane whose program does not track the mouse.
    ///
    /// A press anchors the selection, motion moves the free end - scrolling a
    /// line at a time when the pointer leaves the pane, so a selection can
    /// reach the history - and the release copies it.
    fn select_text(&mut self, id: ClientId, pane: &Arc<Pane>, rect: Rect, mouse: &MouseEventMsg) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        match mouse.kind {
            MouseKind::Down if mouse.button == MouseButton::Left => {
                let (column, row) = pane_local(rect, mouse.column, mouse.row);
                let anchor = LinePos::new(pane.line_at(row - 1), column - 1);
                if let Some(client) = self.clients.get_mut(&id) {
                    client.ui.selection = Some(Selection {
                        pane: pane.id(),
                        anchor,
                        focus: anchor,
                    });
                }
                self.dirty = true;
            }
            MouseKind::Drag => {
                let top = rect.y;
                let bottom = rect.y.saturating_add(rect.height).saturating_sub(1);
                let scrolled = if mouse.row < top {
                    pane.scroll_history(1)
                } else if mouse.row > bottom {
                    pane.scroll_history(-1)
                } else {
                    false
                };
                let (column, row) = pane_local(rect, mouse.column, mouse.row);
                let focus = LinePos::new(pane.line_at(row - 1), column - 1);
                let Some(client) = self.clients.get_mut(&id) else {
                    return;
                };
                let Some(selection) = client.ui.selection.as_mut() else {
                    return;
                };
                if selection.pane != pane.id() {
                    return;
                }
                if selection.focus != focus || scrolled {
                    selection.focus = focus;
                    self.dirty = true;
                }
            }
            MouseKind::Up if mouse.button == MouseButton::Left => self.copy_selection(id),
            _ => {}
        }
    }

    /// Puts the selection on this client's clipboard (as OSC 52) and in the
    /// kill buffer, then clears it.
    fn copy_selection(&mut self, id: ClientId) {
        let selection = self
            .clients
            .get_mut(&id)
            .and_then(|client| client.ui.selection.take());
        self.dirty = true;
        let Some(selection) = selection.filter(|selection| !selection.is_empty()) else {
            return;
        };
        let Some(pane) = self.session.find_pane(selection.pane) else {
            return;
        };
        let (start, end) = selection.bounds();
        let Some(text) = pane.selection_text(start, end) else {
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        self.kill = text.clone();
        if let Some(client) = self.clients.get(&id) {
            let _ = client.tx.send(ServerMessage::Clipboard { text });
        }
    }

    /// This client's project and pane rectangles, or `None` when the client is
    /// not looking at panes.
    fn mouse_geometry(&self, id: ClientId) -> Option<(ProjectId, Vec<(PaneId, Rect)>)> {
        let client = self.clients.get(&id)?;
        if client.ui.mode != Mode::Normal {
            return None;
        }
        let project_id = self.view(id).project?;
        let content = self.session.project_content_area(project_id)?;
        let rects = self
            .session
            .project(project_id)
            .map(|project| project.visible_geometry(content))?;
        Some((project_id, rects))
    }

    /// The pane a button event belongs to, applying the click, drag and release
    /// side effects on the way: a press focuses its pane and starts a drag, a
    /// drag follows the pane it started on, a release ends it.
    fn click_target(
        &mut self,
        id: ClientId,
        mouse: &MouseEventMsg,
        rects: &[(PaneId, Rect)],
        target: Option<(PaneId, Rect)>,
    ) -> Option<(PaneId, Rect)> {
        let drag = self.clients.get(&id).and_then(|client| client.drag_pane);
        match mouse.kind {
            MouseKind::Down => {
                let hit = target?;
                let mut view = self.view(id);
                if self.session.focus_pane_in(&mut view, hit.0) {
                    self.set_view(id, view);
                    self.dirty = true;
                }
                if mouse.button == MouseButton::Left
                    && let Some(client) = self.clients.get_mut(&id)
                {
                    client.drag_pane = Some(hit.0);
                }
                Some(hit)
            }
            MouseKind::Drag => {
                drag.and_then(|pane_id| pane_rect(rects, pane_id).map(|rect| (pane_id, rect)))
            }
            MouseKind::Up => {
                let hit = drag
                    .and_then(|pane_id| pane_rect(rects, pane_id).map(|rect| (pane_id, rect)))
                    .or(target);
                if let Some(client) = self.clients.get_mut(&id) {
                    client.drag_pane = None;
                }
                hit
            }
            MouseKind::ScrollUp | MouseKind::ScrollDown => None,
        }
    }

    /// A wheel notch: the program's own mouse report when it tracks the mouse,
    /// arrow keys for a full-screen program, the pane's history otherwise.
    fn wheel(&mut self, pane: &Arc<Pane>, rect: Rect, mouse: &MouseEventMsg) {
        let up = mouse.kind == MouseKind::ScrollUp;
        match pane.wheel_route() {
            WheelRoute::SgrMouse => self.report_mouse(pane, rect, mouse),
            WheelRoute::CursorKeys => {
                let arrow: &[u8] = if up { b"\x1b[A" } else { b"\x1b[B" };
                for _ in 0..WHEEL_LINES {
                    if let Err(err) = pane.write_input(arrow) {
                        tracing::debug!(error = %err, "could not write to pane");
                        break;
                    }
                }
                self.dirty = true;
            }
            WheelRoute::History => {
                let lines = if up {
                    isize::from(WHEEL_LINES)
                } else {
                    -isize::from(WHEEL_LINES)
                };
                if pane.scroll_history(lines) {
                    self.dirty = true;
                }
            }
        }
    }

    /// Writes text into a pane the way a terminal pastes it: wrapped in
    /// bracketed-paste markers when the program asked for them.
    fn paste(&self, pane: &Arc<Pane>, text: &str) {
        let payload = if pane.with_screen(|screen| screen.bracketed_paste()) {
            format!("\x1b[200~{text}\x1b[201~")
        } else {
            text.to_owned()
        };
        if let Err(err) = pane.write_input(payload.as_bytes()) {
            tracing::debug!(error = %err, "could not paste into pane");
        }
    }

    /// Forwards a mouse event to a program that asked for SGR reports, in the
    /// pane's own coordinates.
    fn report_mouse(&self, pane: &Arc<Pane>, rect: Rect, mouse: &MouseEventMsg) {
        if !pane.reports_sgr_mouse() {
            return;
        }
        let (column, row) = pane_local(rect, mouse.column, mouse.row);
        if let Err(err) = pane.write_input(mouse.sgr(column, row).as_bytes()) {
            tracing::debug!(error = %err, "could not write mouse event to pane");
        }
    }

    fn pane_arc(&self, project_id: ProjectId, pane_id: PaneId) -> Option<Arc<Pane>> {
        self.session
            .project(project_id)
            .and_then(|project| project.panes.get(&pane_id))
            .cloned()
    }

    fn apply_action(&mut self, client: ClientId, action: Action) {
        let mut view = self.view(client);
        match action {
            Action::None => {}
            Action::Forward(bytes) => {
                if let Some(pane) = self.session.view_pane(&view)
                    && let Err(err) = pane.write_input(&bytes)
                {
                    tracing::debug!(error = %err, "could not write to pane");
                }
            }
            Action::CloseClient => self.close_client(client, "detached"),
            Action::SplitPane(direction) => {
                if self
                    .session
                    .split_focused_in(&mut view, direction, PaneIntegration::Select)
                    .is_some()
                {
                    self.set_view(client, view);
                    self.session.save();
                    self.resize_view(&view);
                    self.dirty = true;
                } else {
                    self.set_error(client, "could not split the focused pane");
                }
            }
            Action::MoveSelector { pane, delta } => {
                if self.session.move_selector_in(&view, pane, delta) {
                    self.dirty = true;
                }
            }
            Action::PasteKillBuffer => {
                if !self.kill.is_empty()
                    && let Some(pane) = self.session.view_pane(&view)
                {
                    let text = self.kill.clone();
                    self.paste(&pane, &text);
                }
            }
            Action::ScrollPane(pages) => {
                if let Some(pane) = self.session.view_pane(&view) {
                    let (rows, _) = pane.size();
                    let page = isize::from(rows.saturating_sub(2).max(1) as u8);
                    if pane.scroll_history(page * isize::from(pages)) {
                        self.dirty = true;
                    }
                }
            }
            Action::CommitSelector { pane, integration } => {
                if self
                    .session
                    .choose_integration_in(&mut view, pane, integration)
                {
                    self.set_view(client, view);
                    self.session.save();
                    self.resize_view(&view);
                    self.dirty = true;
                } else {
                    self.set_error(client, "could not open the selected integration");
                }
            }
            Action::ClosePane => {
                if self.session.close_focused_pane_in(&mut view) {
                    self.set_view(client, view);
                    self.session.save();
                    self.resize_view(&view);
                    self.dirty = true;
                }
            }
            Action::Focus(direction) => {
                let area = view
                    .project
                    .and_then(|project| self.session.project_content_area(project))
                    .unwrap_or_default();
                if self.session.focus_direction_in(&mut view, direction, area) {
                    self.set_view(client, view);
                    self.dirty = true;
                }
            }
            Action::ToggleMonocle => {
                if self.session.toggle_monocle_in(&view) {
                    self.resize_view(&view);
                    self.dirty = true;
                }
            }
            Action::SwitchProject(id) => {
                if self.session.switch_project(id) {
                    let focus = self.session.project(id).and_then(|project| project.focus);
                    view = View::of(id, focus);
                    self.set_view(client, view);
                    // Opening a project makes this client its most recent size.
                    if let Some(client) = self.clients.get(&client) {
                        self.session
                            .set_project_view_size(id, (client.rows, client.cols));
                    }
                    self.session.resize_project(id);
                    self.refresh_memory_counts();
                    self.session.save();
                    self.dirty = true;
                }
            }
            Action::CreateProject { cwd, name } => self.create_project(client, cwd, &name),
            Action::OpenProjectPicker(path) => self.open_project_picker(client, path),
            Action::ChooseProjectPath => self.choose_project_path(client),
            Action::EnterPathDir => self.enter_path_dir(client),
            Action::PathPickerParent => self.path_picker_parent(client),
            Action::CreateDirectory { parent, name } => {
                self.create_directory(client, parent, &name)
            }
            Action::DeleteDirectory(path) => self.delete_directory(client, path),
            Action::ArchiveProject(id) => self.archive_project(client, id),
            Action::RestoreProject(id) => self.restore_project(client, id),
            Action::DeleteProject(id) => self.delete_project(client, id),
            Action::RenameProject { id, name } => self.rename_project(client, id, &name),
            Action::CreateMemory(title) => self.create_memory(client, &title),
            Action::ArchiveMemory(slug) => self.archive_memory(client, &slug),
            Action::RestoreMemory(id) => self.restore_memory(client, &id),
            Action::DeleteMemory(id) => self.delete_memory(client, &id),
            Action::LoadArchives => self.load_archives(client),
            Action::LoadMemory => {
                self.reload_memory_for(client);
                self.load_memory_preview_for(client);
                self.dirty = true;
            }
            Action::ReadMemory(slug) => {
                self.load_memory_doc_for(client, &slug);
                self.dirty = true;
            }
            Action::EditMemory(slug) => self.edit_memory(client, &slug),
            Action::RenameMemory { slug, title } => self.rename_memory(client, &slug, &title),
        }
    }

    fn path_picker(&self, client: ClientId) -> Option<&PathPicker> {
        self.clients
            .get(&client)
            .and_then(|client| client.ui.path_picker.as_ref())
    }

    fn open_project_picker(&mut self, client: ClientId, start: PathBuf) {
        let cwd = match canonical_directory(&start) {
            Ok(path) => path,
            Err(err) => {
                self.set_error(client, err);
                return;
            }
        };
        match list_directories(&cwd) {
            Ok(directories) => {
                if let Some(client) = self.clients.get_mut(&client) {
                    client
                        .ui
                        .open_path_picker(PathPicker::new(cwd, directories));
                }
                self.dirty = true;
            }
            Err(err) => self.set_error(client, format!("could not read {}: {err}", cwd.display())),
        }
    }

    fn choose_project_path(&mut self, client: ClientId) {
        let Some((cwd, typed, selected, path_like, new_name)) =
            self.path_picker(client).map(|picker| {
                (
                    picker.cwd.clone(),
                    picker.query.trim().to_owned(),
                    picker.selected_path(),
                    picker.typed_is_path_like(),
                    picker.new_directory_name().map(str::to_owned),
                )
            })
        else {
            self.set_error(client, "no directory selected");
            return;
        };
        if let Some(name) = new_name {
            match create_child_directory(&cwd, &name) {
                Ok(path) => {
                    self.set_status(client, format!("created directory {}", path.display()));
                    self.open_project_name_prompt(client, path);
                }
                Err(err) => self.set_error(client, err),
            }
            return;
        }
        let mut candidates = Vec::new();
        if !typed.is_empty() {
            let mut path = crate::fsutil::expand_tilde(Path::new(&typed));
            if !path.is_absolute() {
                path = cwd.join(path);
            }
            candidates.push(path);
        }
        if !path_like && let Some(path) = selected {
            candidates.push(path);
        }
        let mut chosen = None;
        let mut error = None;
        for candidate in candidates {
            match canonical_directory(&candidate) {
                Ok(path) => {
                    chosen = Some(path);
                    break;
                }
                Err(err) => error = Some(err),
            }
        }
        let Some(cwd) = chosen else {
            self.set_error(
                client,
                error.unwrap_or_else(|| "no directory selected".to_owned()),
            );
            return;
        };
        self.open_project_name_prompt(client, cwd);
    }

    fn open_project_name_prompt(&mut self, client: ClientId, cwd: PathBuf) {
        if let Some(client) = self.clients.get_mut(&client) {
            client.ui.pop_screen();
            let mut prompt = Prompt::new(
                PromptKind::NewProjectName,
                "project name: ",
                default_project_name(&cwd),
            );
            prompt.target = Some(PromptTarget::NewProjectDir(cwd));
            client.ui.open_prompt(prompt);
        }
        self.dirty = true;
    }

    fn enter_path_dir(&mut self, client: ClientId) {
        let Some(path) = self
            .path_picker(client)
            .and_then(|picker| picker.selected_directory())
            .map(Path::to_path_buf)
        else {
            return;
        };
        if let Some(picker) = self
            .clients
            .get_mut(&client)
            .and_then(|client| client.ui.path_picker.as_mut())
        {
            picker.clear_query();
        }
        self.load_path_picker(client, path, None);
        if let Some(picker) = self
            .clients
            .get_mut(&client)
            .and_then(|client| client.ui.path_picker.as_mut())
        {
            picker.selected = 0;
        }
    }

    fn path_picker_parent(&mut self, client: ClientId) {
        let Some(cwd) = self.path_picker(client).map(|picker| picker.cwd.clone()) else {
            return;
        };
        let Some(parent) = cwd.parent().map(Path::to_path_buf) else {
            return;
        };
        self.load_path_picker(client, parent, Some(&cwd));
    }

    fn load_path_picker(&mut self, client: ClientId, cwd: PathBuf, select: Option<&Path>) {
        match list_directories(&cwd) {
            Ok(directories) => {
                if let Some(picker) = self
                    .clients
                    .get_mut(&client)
                    .and_then(|client| client.ui.path_picker.as_mut())
                {
                    picker.cwd = cwd;
                    picker.set_directories(directories);
                    if let Some(path) = select {
                        picker.select_path(path);
                    }
                }
                self.dirty = true;
            }
            Err(err) => self.set_error(client, format!("could not read {}: {err}", cwd.display())),
        }
    }

    fn create_directory(&mut self, client: ClientId, parent: PathBuf, name: &str) {
        self.pop_prompt(client);
        let path = match create_child_directory(&parent, name.trim()) {
            Ok(path) => path,
            Err(err) => {
                self.set_error(client, err);
                return;
            }
        };
        if let Some(picker) = self
            .clients
            .get_mut(&client)
            .and_then(|client| client.ui.path_picker.as_mut())
        {
            picker.clear_query();
        }
        self.load_path_picker(client, parent, Some(&path));
        self.set_status(client, format!("created directory {}", path.display()));
    }

    fn delete_directory(&mut self, client: ClientId, path: PathBuf) {
        let cwd = self.path_picker(client).map(|picker| picker.cwd.clone());
        match remove_empty_directory(&path) {
            Ok(()) => {
                if let Some(cwd) = cwd {
                    self.load_path_picker(client, cwd, None);
                }
                self.set_status(client, format!("deleted directory {}", path.display()));
            }
            Err(err) => self.set_error(client, err),
        }
    }

    fn create_project(&mut self, client: ClientId, cwd: PathBuf, name: &str) {
        self.pop_prompt(client);
        match self
            .session
            .create_project(cwd, Some(name.to_owned()), PaneIntegration::Select)
        {
            Ok(project) => {
                self.refresh_memory_counts();
                self.session.save();
                let focus = self.session.project(project.id).and_then(|p| p.focus);
                let view = View::of(project.id, focus);
                self.set_view(client, view);
                if let Some(c) = self.clients.get(&client) {
                    self.session
                        .set_project_view_size(project.id, (c.rows, c.cols));
                }
                self.resize_view(&view);
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.reset_to_project();
                }
                self.set_status(client, format!("created project {}", project.name));
                self.dirty = true;
            }
            Err(err) => self.set_error(client, err.to_string()),
        }
    }

    fn pop_prompt(&mut self, client: ClientId) {
        if let Some(client) = self.clients.get_mut(&client)
            && client.ui.mode == Mode::Prompt
        {
            client.ui.pop_screen();
        }
    }

    fn rename_project(&mut self, client: ClientId, id: ProjectId, name: &str) {
        let renamed = self.session.rename_project(id, name);
        self.pop_prompt(client);
        match renamed {
            Ok(project) => {
                self.session.save();
                self.set_status(client, format!("renamed project {}", project.name));
                self.dirty = true;
            }
            Err(err) => self.set_error(client, err.to_string()),
        }
    }

    fn rename_memory(&mut self, client: ClientId, slug: &str, title: &str) {
        self.pop_prompt(client);
        let Some((memory, workspace)) = self.memory_context(client, false) else {
            return;
        };
        match memory.update(
            &workspace,
            slug,
            Update {
                title: Some(title.to_owned()),
                ..Default::default()
            },
        ) {
            Ok(doc) => {
                self.reload_memory_for(client);
                self.select_memory(client, &doc.slug);
                self.load_memory_preview_for(client);
                self.set_status(client, format!("renamed memory {}", doc.title));
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn archive_project(&mut self, client: ClientId, id: ProjectId) {
        let record = match self.session.archive_project(id) {
            Ok(record) => record,
            Err(err) => {
                self.set_error(client, err.to_string());
                return;
            }
        };
        self.session.save();
        self.dirty = true;
        let live = self.session.projects().len();
        for other in self.clients.values_mut() {
            if other.ui.mode != Mode::Projects {
                continue;
            }
            other.ui.switcher.pending = None;
            other.ui.switcher.filter_editing = false;
            let len = if other.ui.switcher.archived {
                other.ui.switcher.archived_items.len()
            } else {
                live
            };
            other.ui.switcher.selected = other.ui.switcher.selected.min(len.saturating_sub(1));
        }
        self.set_status(client, format!("archived project {}", record.name));
        // A client whose project just disappeared follows the session default.
        let ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for id in ids {
            let view = self.view(id);
            self.set_view(id, view);
            let no_project = view.project.is_none();
            if let Some(other) = self.clients.get_mut(&id)
                && no_project
                && other.ui.mode == Mode::Normal
            {
                other.ui.start_projects(None, 0);
            }
        }
        self.refresh_project_archives();
        self.refresh_memory_counts();
    }

    fn load_archives(&mut self, client: ClientId) {
        let Some(mode) = self.clients.get(&client).map(|client| client.ui.mode) else {
            return;
        };
        match mode {
            Mode::Projects => {
                let items = self.archived_project_items();
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.switcher.archived_items = items;
                    client.ui.switcher.selected = 0;
                }
                self.dirty = true;
            }
            Mode::Memory => {
                let archived = self
                    .clients
                    .get(&client)
                    .is_some_and(|client| client.ui.memory.archived);
                if archived {
                    self.load_archived_memory(client);
                } else {
                    self.reload_memory_for(client);
                    self.load_memory_preview_for(client);
                }
            }
            _ => {}
        }
    }

    fn load_archived_memory(&mut self, client: ClientId) {
        let Some(cwd) = self
            .session
            .view_project(&self.view(client))
            .map(|project| project.cwd.clone())
        else {
            self.set_memory_error(client, "no active project");
            return;
        };
        let Some(memory) = self.memory.clone() else {
            self.set_memory_error(client, "project memory is disabled");
            return;
        };
        let workspace = match memory.workspace_view(&cwd) {
            Ok(workspace) => workspace,
            Err(err) => {
                self.set_memory_error(client, err.to_string());
                return;
            }
        };
        match memory.archived(&workspace) {
            Ok(docs) => {
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.memory.archived_docs = docs;
                    client.ui.memory.selected = 0;
                }
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn archived_project_items(&self) -> Vec<ArchivedProjectItem> {
        self.session
            .archived_projects()
            .into_iter()
            .map(|record| ArchivedProjectItem {
                id: record.id,
                name: record.name,
                cwd: PathBuf::from(record.cwd),
            })
            .collect()
    }

    fn refresh_project_archives(&mut self) {
        let items = self.archived_project_items();
        for client in self.clients.values_mut() {
            if client.ui.mode == Mode::Projects && client.ui.switcher.archived {
                client.ui.switcher.archived_items = items.clone();
                client.ui.switcher.selected = client
                    .ui
                    .switcher
                    .selected
                    .min(items.len().saturating_sub(1));
            }
        }
    }

    fn restore_project(&mut self, client: ClientId, id: uuid::Uuid) {
        match self.session.restore_archived(id) {
            Ok(project) => {
                self.refresh_memory_counts();
                self.session.save();
                self.session.resize_project(project.id);
                self.refresh_project_archives();
                if let Some(c) = self.clients.get_mut(&client) {
                    c.ui.switcher.archived = false;
                    let projects = self.session.projects();
                    if let Some(index) = projects.iter().position(|item| item.id == project.id) {
                        c.ui.switcher.selected = index;
                    }
                }
                self.set_status(client, format!("restored project {}", project.name));
                self.dirty = true;
            }
            Err(err) => self.set_error(client, err.to_string()),
        }
    }

    fn delete_project(&mut self, client: ClientId, id: uuid::Uuid) {
        match self.session.delete_archived(id) {
            Ok(()) => {
                self.refresh_project_archives();
                self.set_status(client, "deleted archived project");
                self.dirty = true;
            }
            Err(err) => self.set_error(client, err.to_string()),
        }
    }

    fn create_memory(&mut self, client: ClientId, title: &str) {
        self.pop_prompt(client);
        let Some((memory, workspace)) = self.memory_context(client, true) else {
            return;
        };
        match memory.add(
            &workspace,
            NewDoc {
                title: title.to_owned(),
                kind: DocKind::Note,
                body: String::new(),
                ..Default::default()
            },
            &Author::user(),
        ) {
            Ok(doc) => {
                if let Some(c) = self.clients.get_mut(&client) {
                    c.ui.memory.archived = false;
                    c.ui.memory.filter.clear();
                    c.ui.memory.filter_editing = false;
                    c.ui.memory.selected = 0;
                }
                self.reload_memory_for(client);
                self.load_memory_preview_for(client);
                self.select_memory(client, &doc.slug);
                self.refresh_memory_counts();
                self.set_status(client, format!("created memory {}", doc.slug));
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn archive_memory(&mut self, client: ClientId, slug: &str) {
        let Some((memory, workspace)) = self.memory_context(client, false) else {
            return;
        };
        match memory.archive(&workspace, slug) {
            Ok(doc) => {
                self.reload_memory_for(client);
                self.load_memory_preview_for(client);
                self.refresh_memory_counts();
                self.set_status(client, format!("archived memory {}", doc.slug));
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn delete_memory(&mut self, client: ClientId, id: &str) {
        let Some((memory, workspace)) = self.memory_context(client, false) else {
            return;
        };
        match memory.purge_archived(&workspace, id) {
            Ok(()) => {
                self.load_archived_memory(client);
                self.set_status(client, "deleted archived memory");
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn restore_memory(&mut self, client: ClientId, id: &str) {
        let Some((memory, workspace)) = self.memory_context(client, false) else {
            return;
        };
        match memory.restore_archived(&workspace, id) {
            Ok(doc) => {
                if let Some(c) = self.clients.get_mut(&client) {
                    c.ui.memory.archived = false;
                    c.ui.memory.filter.clear();
                    c.ui.memory.filter_editing = false;
                    c.ui.memory.selected = 0;
                }
                self.reload_memory_for(client);
                self.load_memory_preview_for(client);
                self.select_memory(client, &doc.slug);
                self.refresh_memory_counts();
                self.set_status(client, format!("restored memory {}", doc.slug));
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn close_client(&mut self, id: ClientId, reason: &str) {
        if let Some(client) = self.clients.remove(&id) {
            let _ = client.tx.send(ServerMessage::Close {
                reason: reason.to_owned(),
            });
        }
        self.dirty = true;
    }

    /// Memory document counts per project, so the status bar can show the
    /// count for whichever project each client is looking at.
    fn refresh_memory_counts(&mut self) {
        let Some(memory) = self.memory.clone() else {
            return;
        };
        let mut counts = HashMap::new();
        for project in self.session.projects() {
            counts.insert(project.id, count_memories(&memory, &project.cwd));
        }
        if counts != self.memory_counts {
            self.memory_counts = counts;
            self.dirty = true;
        }
    }

    fn tick(&mut self) {
        self.refresh_memory_counts();
        let memory_clients: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, client)| client.ui.mode == Mode::Memory)
            .map(|(id, _)| *id)
            .collect();
        for id in &memory_clients {
            self.reload_memory_for(*id);
            self.load_memory_preview_for(*id);
        }
        if !memory_clients.is_empty() {
            self.dirty = true;
        }
    }

    fn reload_memory_for(&mut self, id: ClientId) {
        if !self.clients.contains_key(&id) {
            return;
        }
        let Some((memory, workspace)) = self.memory_context(id, false) else {
            return;
        };
        match memory.summaries(&workspace, &Filters::default()) {
            Ok(docs) => {
                if let Some(client) = self.clients.get_mut(&id) {
                    client
                        .ui
                        .set_memory_docs(docs, self.integration_warning.clone());
                }
            }
            Err(err) => self.set_memory_error(id, err.to_string()),
        }
    }

    fn memory_context(&mut self, id: ClientId, create: bool) -> Option<(Arc<Memory>, Workspace)> {
        let Some(cwd) = self
            .session
            .view_project(&self.view(id))
            .map(|project| project.cwd.clone())
        else {
            self.set_memory_error(id, "no active project");
            return None;
        };
        let Some(memory) = self.memory.clone() else {
            self.set_memory_error(id, "project memory is disabled");
            return None;
        };
        let resolved = if create {
            memory.workspace_for(&cwd)
        } else {
            memory.workspace_view(&cwd)
        };
        match resolved {
            Ok(workspace) => Some((memory, workspace)),
            Err(err) => {
                self.set_memory_error(id, err.to_string());
                None
            }
        }
    }

    fn select_memory(&mut self, id: ClientId, slug: &str) {
        if let Some(client) = self.clients.get_mut(&id)
            && let Some(index) = client
                .ui
                .visible_docs()
                .iter()
                .position(|doc| doc.slug == slug)
        {
            client.ui.memory.selected = index;
        }
    }

    fn set_error(&mut self, id: ClientId, message: impl Into<String>) {
        if let Some(client) = self.clients.get_mut(&id) {
            client.ui.set_error(message);
        }
    }

    fn set_status(&mut self, id: ClientId, message: impl Into<String>) {
        if let Some(client) = self.clients.get_mut(&id) {
            client.ui.set_status(message);
        }
    }

    fn set_memory_error(&mut self, id: ClientId, message: impl Into<String>) {
        if let Some(client) = self.clients.get_mut(&id) {
            client.ui.set_memory_error(message);
        }
    }

    fn edit_memory(&mut self, client: ClientId, slug: &str) {
        let Some((memory, workspace)) = self.memory_context(client, false) else {
            return;
        };
        let path = match memory.doc_path(&workspace, slug) {
            Ok(path) => path,
            Err(err) => {
                self.set_memory_error(client, err.to_string());
                return;
            }
        };
        if !path.is_file() {
            self.set_memory_error(
                client,
                format!("memory document not found: {}", path.display()),
            );
            return;
        }
        let mut view = self.view(client);
        if self
            .session
            .split_focused_with_file_in(&mut view, Direction::Right, self.editor, &path)
            .is_none()
        {
            self.set_memory_error(client, "could not open the memory for editing");
            return;
        }
        self.set_view(client, view);
        self.session.save();
        self.resize_view(&view);
        self.dirty = true;
        if let Some(client) = self.clients.get_mut(&client) {
            client.ui.reset_to_project();
        }
        self.set_status(client, format!("editing memory {slug}"));
    }

    fn load_memory_preview_for(&mut self, id: ClientId) {
        let slug = self
            .clients
            .get(&id)
            .and_then(|client| client.ui.selected_memory_slug());
        if let Some(slug) = slug {
            self.load_memory_doc_for(id, &slug);
        }
    }

    fn load_memory_doc_for(&mut self, id: ClientId, slug: &str) {
        let Some((memory, workspace)) = self.memory_context(id, false) else {
            return;
        };
        match memory.read(&workspace, slug) {
            Ok(doc) => {
                if let Some(client) = self.clients.get_mut(&id) {
                    client.ui.set_memory_preview(
                        slug,
                        format!("{} [{}]", doc.title, doc.kind),
                        doc.body,
                    );
                }
            }
            Err(err) => self.set_memory_error(id, err.to_string()),
        }
    }

    fn render(&mut self) {
        if self.clients.is_empty() {
            self.dirty = false;
            return;
        }
        if !self.dirty {
            return;
        }

        let warning = self.integration_warning.clone();
        let mut failed = Vec::new();
        for (id, client) in self.clients.iter_mut() {
            let view = self.session.resolve(&client.ui.view);
            // There is no empty pane screen: a client without a project sees
            // the project listing instead.
            if view.project.is_none() && client.ui.mode == Mode::Normal {
                client.ui.start_projects(None, 0);
                client.needs_redraw = true;
            }
            let area = Rect::new(0, 0, client.cols, client.rows);
            let memories = view
                .project
                .and_then(|id| self.memory_counts.get(&id).copied())
                .unwrap_or(0);
            let rendered = ui::render(
                &self.session,
                &client.ui,
                area,
                memories,
                warning.as_deref(),
            );
            let data = client
                .tty
                .draw(&rendered.buffer, rendered.cursor, client.needs_redraw);
            client.needs_redraw = false;
            if data.is_empty() {
                continue;
            }
            if client.tx.send(ServerMessage::Draw { data }).is_err() {
                failed.push(*id);
            }
        }
        for id in failed {
            self.clients.remove(&id);
        }
        self.dirty = false;
    }
}

/// A screen position expressed in the pane's own 1-based coordinates, clamped
/// to the pane so a click on its edge reports the nearest cell inside.
fn pane_local(rect: Rect, column: u16, row: u16) -> (u16, u16) {
    let right = rect.x.saturating_add(rect.width).saturating_sub(1);
    let bottom = rect.y.saturating_add(rect.height).saturating_sub(1);
    (
        column.clamp(rect.x, right) - rect.x + 1,
        row.clamp(rect.y, bottom) - rect.y + 1,
    )
}

fn pane_at(rects: &[(PaneId, Rect)], column: u16, row: u16) -> Option<(PaneId, Rect)> {
    rects.iter().copied().find(|(_, rect)| {
        rect.width > 0
            && rect.height > 0
            && column >= rect.x
            && column < rect.x.saturating_add(rect.width)
            && row >= rect.y
            && row < rect.y.saturating_add(rect.height)
    })
}

fn pane_rect(rects: &[(PaneId, Rect)], pane: PaneId) -> Option<Rect> {
    rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
}

/// Canonicalizes a path picker entry and confirms it is a directory. Errors
/// carry the text shown in the picker.
fn canonical_directory(path: &Path) -> Result<PathBuf, String> {
    match std::fs::canonicalize(path) {
        Ok(path) if path.is_dir() => Ok(path),
        Ok(path) => Err(format!("not a directory: {}", path.display())),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

fn list_directories(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut directories = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            directories.push(path);
        }
    }
    Ok(directories)
}

fn create_child_directory(parent: &Path, name: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(format!("invalid directory name: {name:?}"));
    }
    let path = parent.join(name);
    std::fs::create_dir(&path)
        .map_err(|err| format!("could not create {}: {err}", path.display()))?;
    Ok(path)
}

fn remove_empty_directory(path: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|err| format!("could not inspect {}: {err}", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    std::fs::remove_dir(path).map_err(|err| format!("could not delete {}: {err}", path.display()))
}

fn count_memories(memory: &Memory, cwd: &Path) -> usize {
    memory
        .workspace_view(cwd)
        .map(|workspace| memory.doc_count(&workspace))
        .unwrap_or(0)
}

fn clamp_rows(rows: u16) -> u16 {
    rows.clamp(3, 500)
}

fn clamp_cols(cols: u16) -> u16 {
    cols.clamp(10, 1000)
}

/// Performs the handshake and then relays messages until the socket closes.
async fn connection(
    stream: UnixStream,
    id: ClientId,
    control_tx: mpsc::UnboundedSender<ControlEvent>,
) {
    use crate::protocol::read_message;

    let (mut reader, mut writer) = tokio::io::split(stream);
    let hello = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_message::<_, ClientMessage>(&mut reader),
    )
    .await;
    if matches!(hello, Ok(Ok(Some(ClientMessage::Ping)))) {
        let _ = write_message(&mut writer, &ServerMessage::Pong).await;
        return;
    }
    let (rows, cols) = match hello {
        Ok(Ok(Some(ClientMessage::Hello {
            version,
            rows,
            cols,
        }))) if version == PROTOCOL_VERSION => (clamp_rows(rows), clamp_cols(cols)),
        _ => return,
    };
    if write_message(
        &mut writer,
        &ServerMessage::Welcome {
            version: PROTOCOL_VERSION,
        },
    )
    .await
    .is_err()
    {
        return;
    }

    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    // The writer owns its half. Reading runs in this task without a select!,
    // so a partial message can never be canceled by a pending write.
    tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            if write_message(&mut writer, &message).await.is_err() {
                break;
            }
            if matches!(message, ServerMessage::Close { .. }) {
                break;
            }
        }
    });
    if control_tx
        .send(ControlEvent::Ready {
            id,
            rows,
            cols,
            tx: out_tx,
        })
        .is_err()
    {
        return;
    }

    loop {
        match read_message::<_, ClientMessage>(&mut reader).await {
            Ok(Some(ClientMessage::Key { key })) => {
                if control_tx.send(ControlEvent::Key { id, key }).is_err() {
                    break;
                }
            }
            Ok(Some(ClientMessage::Paste { text })) => {
                if control_tx.send(ControlEvent::Paste { id, text }).is_err() {
                    break;
                }
            }
            Ok(Some(ClientMessage::Mouse { mouse })) => {
                if control_tx.send(ControlEvent::Mouse { id, mouse }).is_err() {
                    break;
                }
            }
            Ok(Some(ClientMessage::Resize { rows, cols })) => {
                if control_tx
                    .send(ControlEvent::Resize {
                        id,
                        rows: clamp_rows(rows),
                        cols: clamp_cols(cols),
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(Some(ClientMessage::Hello { .. })) | Ok(Some(ClientMessage::Ping)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    let _ = control_tx.send(ControlEvent::Gone { id });
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "could not install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_at_ignores_gaps_and_outside_cells() {
        let rects = [
            (PaneId::new(1), Rect::new(0, 0, 10, 5)),
            (PaneId::new(2), Rect::new(11, 0, 10, 5)),
        ];
        assert_eq!(
            pane_at(&rects, 0, 0).map(|(id, _)| id),
            Some(PaneId::new(1))
        );
        assert_eq!(
            pane_at(&rects, 9, 4).map(|(id, _)| id),
            Some(PaneId::new(1))
        );
        assert!(pane_at(&rects, 10, 0).is_none());
        assert_eq!(
            pane_at(&rects, 20, 4).map(|(id, _)| id),
            Some(PaneId::new(2))
        );
        assert!(pane_at(&rects, 0, 5).is_none());
    }

    #[test]
    fn pane_local_reports_pane_relative_cells() {
        let rect = Rect::new(10, 2, 20, 5);
        // A click inside becomes 1-based within the pane.
        assert_eq!(pane_local(rect, 10, 2), (1, 1));
        assert_eq!(pane_local(rect, 15, 4), (6, 3));
        assert_eq!(pane_local(rect, 29, 6), (20, 5));
        // A click on the border or beyond clamps to the nearest cell.
        assert_eq!(pane_local(rect, 0, 0), (1, 1));
        assert_eq!(pane_local(rect, 200, 200), (20, 5));
    }

    #[test]
    fn path_picker_helpers_list_and_delete_only_empty_directories() {
        let root = tempfile::TempDir::new().unwrap();
        let parent = root.path();
        std::fs::create_dir(parent.join("alpha")).unwrap();
        std::fs::create_dir(parent.join("nested")).unwrap();
        std::fs::write(parent.join("file"), b"x").unwrap();
        std::fs::write(parent.join("nested").join("keep"), b"x").unwrap();

        let names: Vec<String> = list_directories(parent)
            .unwrap()
            .iter()
            .map(|path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(names.contains(&"alpha".to_owned()));
        assert!(names.contains(&"nested".to_owned()));
        assert!(!names.contains(&"file".to_owned()));

        let created = create_child_directory(parent, "beta").unwrap();
        assert!(created.is_dir());
        assert!(create_child_directory(parent, "beta").is_err());
        assert!(create_child_directory(parent, "..").is_err());
        assert!(create_child_directory(parent, "a/b").is_err());

        assert!(remove_empty_directory(&parent.join("nested")).is_err());
        std::fs::remove_file(parent.join("nested").join("keep")).unwrap();
        assert!(remove_empty_directory(&parent.join("nested")).is_ok());
        assert!(!parent.join("nested").exists());
    }
}
