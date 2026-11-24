//! The daemon-side event loop: accept clients, apply input, and stream
//! per-client terminal redraws. UI state is shared, like a tmux session.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use ratatui::layout::Rect;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::integrations::{self, IntegrationStatus};
use crate::memory::{Author, DocKind, Filters, Memory, NewDoc};
use crate::protocol::{ClientMessage, PROTOCOL_VERSION, ServerMessage, write_message};
use crate::session::{ProjectId, Session, SessionEvent};
mod tty;

use crate::ui::{self, Action, ArchivedProjectItem, Mode, UiState, input::handle_key};
use tty::Tty;

type ClientId = u64;
type Outbound = mpsc::UnboundedSender<ServerMessage>;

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
    workspace_root: PathBuf,
    integrations: Vec<IntegrationStatus>,
    integration_warning: Option<String>,
    view_size: (u16, u16),
    memory_count: usize,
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
        let integrations = integrations::check_all(&config);
        let integration_warning = integrations
            .iter()
            .find_map(|status| status.readiness.message());
        let view_size = (config.terminal.rows, config.terminal.cols);
        let memory_count = memory
            .as_ref()
            .map_or(0, |memory| count_memories(&session, memory));
        Self {
            session,
            clients: HashMap::new(),
            next_client: 1,
            control_tx,
            control_rx: Some(control_rx),
            memory,
            workspace_root,
            integrations,
            integration_warning,
            view_size,
            memory_count,
            dirty: true,
        }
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
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => self.accept(stream),
                        Err(err) => tracing::warn!(error = %err, "could not accept a client"),
                    }
                }
                event = control_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_control(event);
                        self.drain(&mut control_rx, &mut session_events);
                        self.render();
                    }
                }
                event = session_events.recv() => {
                    if let Some(event) = event {
                        self.handle_session(event);
                        self.drain(&mut control_rx, &mut session_events);
                        self.render();
                    }
                }
                _ = ticker.tick() => {
                    self.tick();
                    self.drain(&mut control_rx, &mut session_events);
                    self.render();
                }
            }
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
                self.clients.insert(
                    id,
                    Client {
                        rows: clamp_rows(rows),
                        cols: clamp_cols(cols),
                        tx,
                        tty: Tty::default(),
                        needs_redraw: true,
                        ui,
                    },
                );
                self.recompute_size();
                self.dirty = true;
            }
            ControlEvent::Key { id, key } => {
                let Some(client) = self.clients.get_mut(&id) else {
                    return;
                };
                let action = handle_key(&mut client.ui, &self.session, &key);
                self.apply_action(id, action);
                // A mode change can remove/add this client from the shared
                // pane-size calculation.
                self.recompute_size();
                // All client-local screens and shared state changes need a
                // repaint; per-client diffs keep the other outputs quiet.
                self.dirty = true;
            }
            ControlEvent::Paste { id, text } => {
                let Some(mode) = self.clients.get(&id).map(|client| client.ui.mode) else {
                    return;
                };
                match mode {
                    Mode::Normal => {
                        if let Some(pane) = self.session.active_pane() {
                            let bracketed = pane.with_screen(|screen| screen.bracketed_paste());
                            let payload = if bracketed {
                                format!("\x1b[200~{text}\x1b[201~")
                            } else {
                                text
                            };
                            if let Err(err) = pane.write_input(payload.as_bytes()) {
                                tracing::debug!(error = %err, "could not paste into pane");
                            }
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
                    Mode::Projects | Mode::Memory | Mode::Help => {}
                }
            }
            ControlEvent::Resize { id, rows, cols } => {
                if let Some(client) = self.clients.get_mut(&id) {
                    client.rows = clamp_rows(rows);
                    client.cols = clamp_cols(cols);
                    client.needs_redraw = true;
                    client.tty = Tty::default();
                }
                self.recompute_size();
                // A full-screen panel may not affect the shared pane size, and
                // a non-smallest pane view may not either; the client's own
                // terminal still needs a fresh full redraw.
                self.dirty = true;
            }
            ControlEvent::Gone { id } => {
                self.clients.remove(&id);
                self.recompute_size();
            }
        }
    }

    fn handle_session(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::PaneOutput { pane } | SessionEvent::PaneStatus { pane } => {
                if self.session.pane_is_active(pane) {
                    self.dirty = true;
                }
            }
        }
    }

    fn recompute_size(&mut self) {
        // Only clients showing panes constrain pane geometry. A client on the
        // project selector/help/memory screen has its own independent size.
        let rows = self
            .clients
            .values()
            .filter(|client| !client.ui.mode.is_fullscreen())
            .map(|client| client.rows)
            .min()
            .unwrap_or(self.view_size.0);
        let cols = self
            .clients
            .values()
            .filter(|client| !client.ui.mode.is_fullscreen())
            .map(|client| client.cols)
            .min()
            .unwrap_or(self.view_size.1);
        if (rows, cols) != self.view_size {
            self.view_size = (rows, cols);
            self.dirty = true;
        }
    }

    fn apply_action(&mut self, client: ClientId, action: Action) {
        match action {
            Action::None => {}
            Action::Forward(bytes) => {
                if let Some(pane) = self.session.active_pane()
                    && let Err(err) = pane.write_input(&bytes)
                {
                    tracing::debug!(error = %err, "could not write to pane");
                }
            }
            Action::CloseClient => self.close_client(client, "detached"),
            Action::Split(direction) => {
                if self.session.split_focused(direction).is_some() {
                    self.save();
                    self.resize();
                    self.dirty = true;
                } else if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.set_error("could not split the focused pane");
                }
            }
            Action::ClosePane => {
                if self.session.close_focused_pane() {
                    self.save();
                    self.resize();
                    self.dirty = true;
                }
            }
            Action::Focus(direction) => {
                let content = self.content_area();
                if self.session.focus_direction(direction, content) {
                    self.dirty = true;
                }
            }
            Action::SwitchProject(id) => {
                if self.session.switch_project(id) {
                    self.refresh_memory_count();
                    self.save();
                    self.resize();
                    self.dirty = true;
                }
            }
            Action::CreateProject(value) => match self.create_project(&value) {
                Ok(name) => {
                    self.refresh_memory_count();
                    if let Some(client) = self.clients.get_mut(&client) {
                        client.ui.reset_to_project();
                        client.ui.set_status(format!("created project {name}"));
                    }
                    self.dirty = true;
                }
                Err(err) => {
                    if let Some(client) = self.clients.get_mut(&client) {
                        client.ui.pop_screen();
                        client.ui.set_error(err);
                    }
                }
            },
            Action::ArchiveProject(id) => self.archive_project(client, id),
            Action::RestoreProject(id) => self.restore_project(client, id),
            Action::DeleteProject(id) => self.delete_project(client, id),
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
        }
    }

    fn create_project(&mut self, value: &str) -> Result<String, String> {
        let expanded = shellexpand::tilde(value).into_owned();
        let mut path = PathBuf::from(expanded);
        if !path.is_absolute() {
            path = self.workspace_root.join(path);
        }
        let path =
            std::fs::canonicalize(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        if !path.is_dir() {
            return Err(format!("{} is not a directory", path.display()));
        }
        let project = self
            .session
            .create_project(path, None)
            .map_err(|err| err.to_string())?;
        self.save();
        self.resize();
        Ok(project.name)
    }

    fn archive_project(&mut self, client: ClientId, id: ProjectId) {
        let Some(record) = self.session.remove_project(id) else {
            return;
        };
        self.session.archive_project(&record);
        self.save();
        self.resize();
        self.dirty = true;
        let projects = self.session.projects();
        let active = projects.iter().position(|project| project.active);
        let len = projects.len();
        for other in self.clients.values_mut() {
            if other.ui.mode == Mode::Projects {
                other.ui.switcher.selected = other.ui.switcher.selected.min(len.saturating_sub(1));
            }
        }
        if let Some(other) = self.clients.get_mut(&client) {
            let selected = other.ui.switcher.selected.min(len.saturating_sub(1));
            other.ui.refresh_projects(active, len);
            other.ui.switcher.selected = selected;
            other
                .ui
                .set_status(format!("archived project {}", record.name));
        }
        if self.session.active_project().is_none() {
            for other in self.clients.values_mut() {
                if other.ui.mode == Mode::Normal {
                    other.ui.start_projects(None, 0);
                }
            }
        }
        self.refresh_project_archives();
        self.refresh_memory_count();
    }

    fn load_archives(&mut self, client: ClientId) {
        let Some(mode) = self.clients.get(&client).map(|client| client.ui.mode) else {
            return;
        };
        match mode {
            Mode::Projects => {
                let items: Vec<ArchivedProjectItem> = self
                    .session
                    .archived_projects()
                    .into_iter()
                    .map(|record| ArchivedProjectItem {
                        id: record.id,
                        name: record.name,
                        cwd: PathBuf::from(record.cwd),
                    })
                    .collect();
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
            .active_project()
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

    fn refresh_project_archives(&mut self) {
        let items: Vec<ArchivedProjectItem> = self
            .session
            .archived_projects()
            .into_iter()
            .map(|record| ArchivedProjectItem {
                id: record.id,
                name: record.name,
                cwd: PathBuf::from(record.cwd),
            })
            .collect();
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
                self.refresh_memory_count();
                self.save();
                self.resize();
                self.refresh_project_archives();
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.switcher.archived = false;
                    let projects = self.session.projects();
                    if let Some(index) = projects.iter().position(|item| item.id == project.id) {
                        client.ui.switcher.selected = index;
                    }
                    client
                        .ui
                        .set_status(format!("restored project {}", project.name));
                }
                self.dirty = true;
            }
            Err(err) => {
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.set_error(err.to_string());
                }
            }
        }
    }

    fn delete_project(&mut self, client: ClientId, id: uuid::Uuid) {
        match self.session.delete_archived(id) {
            Ok(()) => {
                self.refresh_project_archives();
                self.load_archives(client);
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.set_status("deleted archived project");
                }
                self.dirty = true;
            }
            Err(err) => {
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.set_error(err.to_string());
                }
            }
        }
    }

    fn create_memory(&mut self, client: ClientId, title: &str) {
        let Some(cwd) = self
            .session
            .active_project()
            .map(|project| project.cwd.clone())
        else {
            self.set_memory_error(client, "no active project");
            return;
        };
        let Some(memory) = self.memory.clone() else {
            self.set_memory_error(client, "project memory is disabled");
            return;
        };
        let workspace = match memory.workspace_for(&cwd) {
            Ok(workspace) => workspace,
            Err(err) => {
                self.set_memory_error(client, err.to_string());
                return;
            }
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
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.pop_screen();
                    client.ui.memory.archived = false;
                    client.ui.memory.filter.clear();
                    client.ui.memory.filter_editing = false;
                    client.ui.memory.selected = 0;
                }
                self.reload_memory_for(client);
                self.load_memory_preview_for(client);
                if let Some(client) = self.clients.get_mut(&client)
                    && let Some(index) = client
                        .ui
                        .memory
                        .docs
                        .iter()
                        .position(|candidate| candidate.slug == doc.slug)
                {
                    client.ui.memory.selected = index;
                }
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.set_status(format!("created memory {}", doc.slug));
                }
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn archive_memory(&mut self, client: ClientId, slug: &str) {
        let Some(cwd) = self
            .session
            .active_project()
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
        match memory.archive(&workspace, slug) {
            Ok(doc) => {
                self.reload_memory_for(client);
                self.load_memory_preview_for(client);
                self.refresh_memory_count();
                if let Some(client) = self.clients.get_mut(&client) {
                    client
                        .ui
                        .set_status(format!("archived memory {}", doc.slug));
                }
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn delete_memory(&mut self, client: ClientId, id: &str) {
        let Some(cwd) = self
            .session
            .active_project()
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
        match memory.purge_archived(&workspace, id) {
            Ok(()) => {
                self.load_archived_memory(client);
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.set_status("deleted archived memory");
                }
                self.dirty = true;
            }
            Err(err) => self.set_memory_error(client, err.to_string()),
        }
    }

    fn restore_memory(&mut self, client: ClientId, id: &str) {
        let Some(cwd) = self
            .session
            .active_project()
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
        match memory.restore_archived(&workspace, id) {
            Ok(doc) => {
                if let Some(client) = self.clients.get_mut(&client) {
                    client.ui.memory.archived = false;
                    client.ui.memory.filter.clear();
                    client.ui.memory.filter_editing = false;
                    client.ui.memory.selected = 0;
                }
                self.reload_memory_for(client);
                self.load_memory_preview_for(client);
                if let Some(client) = self.clients.get_mut(&client)
                    && let Some(index) = client
                        .ui
                        .memory
                        .docs
                        .iter()
                        .position(|candidate| candidate.slug == doc.slug)
                {
                    client.ui.memory.selected = index;
                }
                self.refresh_memory_count();
                if let Some(client) = self.clients.get_mut(&client) {
                    client
                        .ui
                        .set_status(format!("restored memory {}", doc.slug));
                }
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
        self.recompute_size();
        self.dirty = true;
    }

    fn save(&self) {
        self.session.save();
    }

    fn content_area(&self) -> Rect {
        let (rows, cols) = self.view_size;
        if rows >= 2 {
            Rect::new(0, 0, cols, rows - 1)
        } else {
            Rect::new(0, 0, cols, rows)
        }
    }

    fn resize(&mut self) {
        let content = self.content_area();
        self.session.resize_active(content);
    }

    fn refresh_memory_count(&mut self) {
        let count = self
            .memory
            .as_ref()
            .map_or(0, |memory| count_memories(&self.session, memory));
        if count != self.memory_count {
            self.memory_count = count;
            self.dirty = true;
        }
    }

    fn tick(&mut self) {
        self.refresh_memory_count();
        let memory_clients: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, client)| client.ui.mode == Mode::Memory)
            .map(|(id, _)| *id)
            .collect();
        for id in memory_clients {
            self.reload_memory_for(id);
            self.load_memory_preview_for(id);
            self.dirty = true;
        }
        for status in &self.integrations {
            if let Some(message) = status.readiness.message() {
                tracing::debug!(integration = status.name, %message, "integration advisory");
            }
        }
    }

    fn reload_memory_for(&mut self, id: ClientId) {
        if !self.clients.contains_key(&id) {
            return;
        }
        let active = self
            .session
            .active_project()
            .map(|project| project.cwd.clone());
        let Some(cwd) = active else {
            if let Some(client) = self.clients.get_mut(&id) {
                client
                    .ui
                    .set_memory_docs(Vec::new(), Some("no active project".into()));
            }
            return;
        };
        let Some(memory) = self.memory.clone() else {
            if let Some(client) = self.clients.get_mut(&id) {
                client
                    .ui
                    .set_memory_docs(Vec::new(), Some("project memory is disabled".into()));
            }
            return;
        };
        let workspace = match memory.workspace_view(&cwd) {
            Ok(workspace) => workspace,
            Err(err) => {
                self.set_memory_error(id, err.to_string());
                return;
            }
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

    fn set_memory_error(&mut self, id: ClientId, message: impl Into<String>) {
        if let Some(client) = self.clients.get_mut(&id) {
            client.ui.set_memory_error(message);
        }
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
        let Some(cwd) = self
            .session
            .active_project()
            .map(|project| project.cwd.clone())
        else {
            self.set_memory_error(id, "no active project");
            return;
        };
        let Some(memory) = self.memory.clone() else {
            self.set_memory_error(id, "project memory is disabled");
            return;
        };
        let workspace = match memory.workspace_view(&cwd) {
            Ok(workspace) => workspace,
            Err(err) => {
                self.set_memory_error(id, err.to_string());
                return;
            }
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
        let (rows, cols) = self.view_size;
        let area = Rect::new(0, 0, cols, rows);
        self.resize();

        let warning = self.integration_warning.clone();
        let mut failed = Vec::new();
        for (id, client) in self.clients.iter_mut() {
            // There is no empty pane screen: when no project is active, the
            // project listing is the root screen.
            if self.session.active_project().is_none() && client.ui.mode == Mode::Normal {
                client.ui.start_projects(None, 0);
                client.needs_redraw = true;
            }
            // Full-screen panels use the client's own terminal size. Pane
            // views use the shared minimum size so one PTY has one geometry.
            let area = if client.ui.mode.is_fullscreen() {
                Rect::new(0, 0, client.cols, client.rows)
            } else {
                area
            };
            let rendered = ui::render(
                &self.session,
                &client.ui,
                area,
                self.memory_count,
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
        if !self.clients.is_empty() {
            self.recompute_size();
        }
        self.dirty = false;
    }
}

fn count_memories(session: &Session, memory: &Memory) -> usize {
    let Some(cwd) = session.active_project().map(|project| project.cwd.clone()) else {
        return 0;
    };
    memory
        .workspace_view(&cwd)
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
