use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use unicode_segmentation::UnicodeSegmentation;

use crate::aside;
use crate::chat::{ChatItem, ChatLog, ChatPosition, ChatScroll, ChatSelection, Timing};
use crate::commands;
use crate::compaction::{self, CompactionOutcome, CompactionPreparation};
use crate::editor::Editor;
use crate::goal::{self, Goal};
use crate::harness::{
    DummyHarness, Harness, HarnessContext, QueueKind, RunMetrics, SessionState, Status,
    StreamUpdate,
};
use crate::mcp::{self, Snapshot};
use crate::menu::{Menu, MenuAction, MenuKind};
use crate::providers::{self, ModelChoice, ModelVisibility, ProviderStatus};
use crate::session::{self, BranchPoint, SessionInfo, SessionManager, SessionUsage};
use crate::tps::{self, TpsMeter};
use crate::tree::TreeView;

const MOUSE_SCROLL_LINES: usize = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    OpenExternalEditor,
    CopySelection,
    OpenUrl(String),
}

#[derive(Debug, Clone)]
struct PlaceholderFill {
    command: &'static str,
    value: String,
    description: String,
}

struct CompactionRun {
    outcome: Result<CompactionOutcome, anyhow::Error>,
    preparation: CompactionPreparation,
    model: ModelChoice,
    system_prompt: String,
}

struct GoalRun {
    generation: u64,
    cost_usd: f64,
    result: anyhow::Result<goal::Evaluation>,
}

struct AsideResult {
    question: String,
    elapsed: Duration,
    cost_usd: f64,
    outcome: anyhow::Result<aside::AsideAnswer>,
}

#[derive(Debug, Clone, Copy)]
struct CacheBaseline {
    prompt_tokens: u64,
    reported: bool,
}

#[derive(Debug)]
pub(crate) struct BranchView {
    pub(crate) points: Vec<BranchPoint>,
    pub(crate) selected: usize,
    pub(crate) message: Option<String>,
}

impl BranchView {
    pub(crate) fn open(points: Vec<BranchPoint>) -> Self {
        Self {
            message: None,
            selected: points.len().saturating_sub(1),
            points,
        }
    }

    fn select(&mut self, forward: bool) {
        if self.points.is_empty() {
            return;
        }
        self.selected = if forward {
            (self.selected + 1) % self.points.len()
        } else {
            self.selected
                .checked_sub(1)
                .unwrap_or(self.points.len() - 1)
        };
    }
}

#[derive(Debug)]
pub(crate) struct SessionView {
    pub(crate) sessions: Vec<SessionInfo>,
    pub(crate) selected: usize,
    pub(crate) all: bool,
    pub(crate) show_archived: bool,
    pub(crate) message: Option<String>,
    pub(crate) input: Option<String>,
    pub(crate) rename_path: Option<PathBuf>,
    pub(crate) pending_delete: Option<PathBuf>,
}

impl SessionView {
    fn open(cwd: &Path, custom: Option<&Path>, all: bool, data_dir: &Path) -> Self {
        let mut view = Self {
            sessions: Vec::new(),
            selected: 0,
            all,
            show_archived: false,
            message: None,
            input: None,
            rename_path: None,
            pending_delete: None,
        };
        view.reload(cwd, custom, data_dir);
        view
    }

    fn reload(&mut self, cwd: &Path, custom: Option<&Path>, data_dir: &Path) {
        match session::list(cwd, custom, self.all, data_dir) {
            Ok(mut sessions) => {
                if self.show_archived
                    && let Ok(mut archived) =
                        session::list_archived(cwd, custom, self.all, data_dir)
                {
                    sessions.append(&mut archived);
                }
                self.sessions = sessions;
                self.message = None;
            }
            Err(error) => {
                self.sessions.clear();
                self.message = Some(format!("Could not list sessions: {error:#}"));
            }
        }
        self.selected = self.selected.min(self.sessions.len().saturating_sub(1));
    }

    fn select(&mut self, forward: bool) {
        if self.sessions.is_empty() {
            return;
        }
        self.selected = if forward {
            (self.selected + 1) % self.sessions.len()
        } else {
            self.selected
                .checked_sub(1)
                .unwrap_or(self.sessions.len() - 1)
        };
    }

    fn selected(&self) -> Option<&SessionInfo> {
        self.sessions.get(self.selected)
    }
}

#[derive(Debug)]
pub(crate) struct ProviderView {
    pub(crate) statuses: Vec<ProviderStatus>,
    pub(crate) selected: usize,
    pub(crate) input: Option<String>,
    pub(crate) entering_base_url: bool,
    pub(crate) base_url: Option<String>,
    pub(crate) oauth_verifier: Option<String>,
    pub(crate) oauth_state: Option<String>,
    pub(crate) message: Option<String>,
}

impl ProviderView {
    pub(crate) fn open(data_dir: &Path) -> Self {
        Self {
            statuses: providers::statuses(data_dir),
            selected: 0,
            input: None,
            entering_base_url: false,
            base_url: None,
            oauth_verifier: None,
            oauth_state: None,
            message: None,
        }
    }

    fn reload(&mut self, data_dir: &Path) {
        let selected = self.selected_id();
        self.statuses = providers::statuses(data_dir);
        if let Some(id) = selected
            && let Some(index) = self.statuses.iter().position(|status| status.id == id)
        {
            self.selected = index;
            return;
        }
        self.selected = self.selected.min(self.statuses.len().saturating_sub(1));
    }

    fn selected_id(&self) -> Option<String> {
        self.statuses
            .get(self.selected)
            .map(|status| status.id.clone())
    }

    fn select(&mut self, forward: bool) {
        if self.statuses.is_empty() {
            return;
        }
        self.selected = if forward {
            (self.selected + 1) % self.statuses.len()
        } else {
            self.selected
                .checked_sub(1)
                .unwrap_or(self.statuses.len() - 1)
        };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpAddTransport {
    Stdio,
    Http,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpAddField {
    Name,
    Transport,
    Scope,
    Command,
    Args,
    Env,
    Cwd,
    Url,
    Headers,
    Description,
}

impl McpAddField {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Name => "name *",
            Self::Transport => "type",
            Self::Scope => "scope",
            Self::Command => "command *",
            Self::Args => "args",
            Self::Env => "env",
            Self::Cwd => "cwd",
            Self::Url => "url *",
            Self::Headers => "headers",
            Self::Description => "description",
        }
    }

    pub(crate) fn is_toggle(self) -> bool {
        matches!(self, Self::Transport | Self::Scope)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct McpAddForm {
    pub(crate) field: usize,
    pub(crate) transport: McpAddTransport,
    pub(crate) scope: mcp::AddScope,
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) args: String,
    pub(crate) env: String,
    pub(crate) cwd: String,
    pub(crate) url: String,
    pub(crate) headers: String,
    pub(crate) description: String,
    pub(crate) error: Option<String>,
}

impl Default for McpAddForm {
    fn default() -> Self {
        Self {
            field: 0,
            transport: McpAddTransport::Stdio,
            scope: mcp::AddScope::User,
            name: String::new(),
            command: String::new(),
            args: String::new(),
            env: String::new(),
            cwd: String::new(),
            url: String::new(),
            headers: String::new(),
            description: String::new(),
            error: None,
        }
    }
}

impl McpAddForm {
    pub(crate) fn fields(&self) -> Vec<McpAddField> {
        let mut fields = vec![
            McpAddField::Name,
            McpAddField::Transport,
            McpAddField::Scope,
        ];
        match self.transport {
            McpAddTransport::Stdio => fields.extend([
                McpAddField::Command,
                McpAddField::Args,
                McpAddField::Env,
                McpAddField::Cwd,
            ]),
            McpAddTransport::Http => fields.extend([McpAddField::Url, McpAddField::Headers]),
        }
        fields.push(McpAddField::Description);
        fields
    }

    pub(crate) fn selected_field(&self) -> McpAddField {
        let fields = self.fields();
        fields
            .get(self.field.min(fields.len().saturating_sub(1)))
            .copied()
            .unwrap_or(McpAddField::Name)
    }

    pub(crate) fn value(&self, field: McpAddField) -> &str {
        match field {
            McpAddField::Name => &self.name,
            McpAddField::Transport => match self.transport {
                McpAddTransport::Stdio => "stdio",
                McpAddTransport::Http => "http",
            },
            McpAddField::Scope => match self.scope {
                mcp::AddScope::User => "user",
                mcp::AddScope::Project => "project",
            },
            McpAddField::Command => &self.command,
            McpAddField::Args => &self.args,
            McpAddField::Env => &self.env,
            McpAddField::Cwd => &self.cwd,
            McpAddField::Url => &self.url,
            McpAddField::Headers => &self.headers,
            McpAddField::Description => &self.description,
        }
    }

    fn value_mut(&mut self, field: McpAddField) -> Option<&mut String> {
        match field {
            McpAddField::Name => Some(&mut self.name),
            McpAddField::Command => Some(&mut self.command),
            McpAddField::Args => Some(&mut self.args),
            McpAddField::Env => Some(&mut self.env),
            McpAddField::Cwd => Some(&mut self.cwd),
            McpAddField::Url => Some(&mut self.url),
            McpAddField::Headers => Some(&mut self.headers),
            McpAddField::Description => Some(&mut self.description),
            McpAddField::Transport | McpAddField::Scope => None,
        }
    }

    fn move_field(&mut self, forward: bool) {
        let count = self.fields().len();
        if count == 0 {
            return;
        }
        self.field = if forward {
            (self.field + 1) % count
        } else {
            self.field.checked_sub(1).unwrap_or(count - 1)
        };
        self.error = None;
    }

    fn toggle(&mut self) {
        match self.selected_field() {
            McpAddField::Transport => {
                self.transport = match self.transport {
                    McpAddTransport::Stdio => McpAddTransport::Http,
                    McpAddTransport::Http => McpAddTransport::Stdio,
                };
                let count = self.fields().len();
                self.field = self.field.min(count.saturating_sub(1));
            }
            McpAddField::Scope => {
                self.scope = match self.scope {
                    mcp::AddScope::User => mcp::AddScope::Project,
                    mcp::AddScope::Project => mcp::AddScope::User,
                };
            }
            _ => {}
        }
        self.error = None;
    }

    fn push_text(&mut self, text: &str) {
        let field = self.selected_field();
        if field.is_toggle() {
            if text == " " {
                self.toggle();
            }
            return;
        }
        if let Some(value) = self.value_mut(field) {
            value.push_str(text);
        }
        self.error = None;
    }

    fn pop_text(&mut self) {
        let field = self.selected_field();
        if let Some(value) = self.value_mut(field) {
            pop_grapheme(value);
        }
        self.error = None;
    }

    fn clear_text(&mut self) {
        let field = self.selected_field();
        if let Some(value) = self.value_mut(field) {
            value.clear();
        }
        self.error = None;
    }
}

#[derive(Debug, Clone)]
pub(crate) struct McpLogin {
    pub(crate) server: String,
    pub(crate) url: Option<String>,
    pub(crate) input: Option<String>,
}

#[derive(Debug)]
struct McpSignInJob {
    server: String,
    control: Arc<Mutex<mcp::oauth::SignInControl>>,
    receiver: Receiver<mcp::oauth::SignInEvent>,
}

#[derive(Debug, Clone)]
pub(crate) struct McpToolEdit {
    pub(crate) server: String,
    pub(crate) tool: String,
    pub(crate) field: usize,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) mcp_prefix: bool,
    pub(crate) provider_prefix: bool,
    pub(crate) error: Option<String>,
}

#[derive(Debug)]
pub(crate) struct McpView {
    pub(crate) snapshot: Snapshot,
    pub(crate) selected: usize,
    pub(crate) detail: bool,
    pub(crate) scroll: usize,
    /// The selected row when the tools picker is open.
    pub(crate) tool_selection: Option<usize>,
    pub(crate) message: Option<String>,
    pub(crate) login: Option<McpLogin>,
    pub(crate) add: Option<McpAddForm>,
    pub(crate) tool_edit: Option<McpToolEdit>,
}

impl McpView {
    pub(crate) fn open(config_dir: &Path, data_dir: &Path, cwd: &Path) -> Self {
        let mut view = Self {
            snapshot: Snapshot::default(),
            selected: 0,
            detail: false,
            scroll: 0,
            tool_selection: None,
            message: None,
            login: None,
            add: None,
            tool_edit: None,
        };
        view.reload(config_dir, data_dir, cwd);
        view
    }

    pub(crate) fn reload(&mut self, config_dir: &Path, data_dir: &Path, cwd: &Path) {
        let selected_name = self.selected().map(|status| status.name.clone());
        let selected_tool_name = self.selected_tool().map(|tool| tool.name.clone());
        self.snapshot = mcp::snapshot(data_dir, config_dir, cwd);
        self.snapshot.servers.sort_by(|left, right| {
            left.state
                .attention_rank(left.enabled)
                .cmp(&right.state.attention_rank(right.enabled))
                .then_with(|| left.name.cmp(&right.name))
        });
        if let Some(name) = selected_name
            && let Some(index) = self
                .snapshot
                .servers
                .iter()
                .position(|status| status.name == name)
        {
            self.selected = index;
            if let Some(selection) = self.tool_selection {
                let tools = self.tools();
                self.tool_selection = Some(
                    selected_tool_name
                        .and_then(|name| tools.iter().position(|tool| tool.name == name))
                        .unwrap_or_else(|| selection.min(tools.len().saturating_sub(1))),
                );
            }
            return;
        }
        self.selected = self
            .selected
            .min(self.snapshot.servers.len().saturating_sub(1));
        self.tool_selection = None;
    }

    pub(crate) fn selected(&self) -> Option<&mcp::ServerStatus> {
        self.snapshot.servers.get(self.selected)
    }

    fn tools(&self) -> &[mcp::ToolStatus] {
        self.selected().map_or(&[], |status| &status.tools)
    }

    fn selected_tool(&self) -> Option<&mcp::ToolStatus> {
        self.tools().get(self.tool_selection?)
    }

    fn move_tool_selection(&mut self, forward: bool, step: usize) {
        if let Some(selection) = self.tool_selection {
            self.tool_selection = Some(if forward {
                selection
                    .saturating_add(step)
                    .min(self.tools().len().saturating_sub(1))
            } else {
                selection.saturating_sub(step)
            });
        }
    }

    fn select(&mut self, forward: bool) {
        if self.snapshot.servers.is_empty() {
            return;
        }
        self.selected = if forward {
            (self.selected + 1) % self.snapshot.servers.len()
        } else {
            self.selected
                .checked_sub(1)
                .unwrap_or(self.snapshot.servers.len() - 1)
        };
        self.scroll = 0;
    }

    fn select_page(&mut self, forward: bool) {
        if self.snapshot.servers.is_empty() {
            return;
        }
        self.selected = if forward {
            (self.selected + 5).min(self.snapshot.servers.len() - 1)
        } else {
            self.selected.saturating_sub(5)
        };
        self.scroll = 0;
    }
}

#[derive(Debug)]
pub struct App {
    pub chat: ChatLog,
    pub editor: Editor,
    pub status: Status,
    pub show_thinking: bool,
    pub show_tool_content: bool,
    tool_expansion_overrides: HashMap<usize, bool>,
    tool_expansion_revision: u64,
    tool_click_candidate: Option<usize>,
    pub(crate) chat_scroll: ChatScroll,
    pub(crate) chat_layout: crate::ui::ChatLayout,
    pub(crate) chat_area: Rect,
    pub(crate) chat_visible_start: usize,
    pub(crate) chat_selection: Option<ChatSelection>,
    pub(crate) selected_text: Option<String>,
    harness: Box<dyn Harness>,
    pub(crate) pending_actions: VecDeque<AppAction>,
    pub(crate) menu: Option<Menu>,
    pub(crate) menu_key: Option<(String, usize)>,
    command_menu: bool,
    pub(crate) model_picker_open: bool,
    command_menu_draft: Option<(String, usize)>,
    placeholder_fill: Option<PlaceholderFill>,
    prompt_history_index: Option<usize>,
    prompt_history_draft: Option<Editor>,
    pub(crate) provider_view: Option<ProviderView>,
    pub(crate) mcp_view: Option<McpView>,
    mcp_refresh: Option<Receiver<Result<String, String>>>,
    mcp_signin: Option<McpSignInJob>,
    pub(crate) session_view: Option<SessionView>,
    pub(crate) branch_view: Option<BranchView>,
    pub(crate) provider_data_dir: PathBuf,
    /// User configuration directory, `~/.config/qw` by default.
    pub(crate) config_dir: PathBuf,
    pub(crate) session: SessionManager,
    default_model: Option<(String, String)>,
    pub(crate) model_choices: Vec<ModelChoice>,
    pub(crate) model_visibility: ModelVisibility,
    pub(crate) show_hidden_models: bool,
    pub(crate) current_model: Option<ModelChoice>,
    pub(crate) tree_view: Option<TreeView>,
    focused: bool,
    cursor_blink: bool,
    cursor_blink_reset: bool,
    spinner_frame: usize,
    stream_text_index: Option<usize>,
    stream_thinking_index: Option<usize>,
    /// Where the current response's first tool entry starts, so streamed text,
    /// thinking, and completed items stay before tool calls queued mid-stream.
    stream_tool_floor: Option<usize>,
    /// Completed tools waiting for streamed text or earlier parallel calls.
    pending_tool_saves: HashSet<String>,
    cache_baseline: Option<CacheBaseline>,
    goal: Goal,
    goal_evaluation: Option<Receiver<GoalRun>>,
    goal_pending_eval: bool,
    goal_pending_continuation: Option<String>,
    goal_last_turn_used_tools: bool,
    aside_runs: Vec<Receiver<AsideResult>>,
    pub(crate) subagents: crate::subagents::SubagentHub,
    max_subagents: usize,
    max_async_processes: usize,
    subagent_running_count: usize,
    subagent_cost_accounted: f64,
    process_running_count: usize,
    subagent_wake_suppressed: bool,
    pub(crate) steer_queue: VecDeque<String>,
    pub(crate) follow_up_queue: VecDeque<String>,
    tps: TpsMeter,
    tps_rendered_at: Instant,
    live_tools: HashMap<String, Instant>,
    queued_tools: HashSet<String>,
    compaction: Option<Receiver<CompactionRun>>,
    resume_after_compaction: bool,
    should_quit: bool,
}

impl App {
    pub fn new(directory: String) -> Self {
        Self::with_harness(directory, Box::<DummyHarness>::default())
    }

    pub fn with_harness(directory: String, harness: Box<dyn Harness>) -> Self {
        let mut app = Self {
            chat: ChatLog::default(),
            editor: Editor::default(),
            status: Status::new(directory),
            show_thinking: false,
            show_tool_content: false,
            tool_expansion_overrides: HashMap::new(),
            tool_expansion_revision: 0,
            tool_click_candidate: None,
            chat_scroll: ChatScroll::default(),
            chat_layout: crate::ui::ChatLayout::default(),
            chat_area: Rect::ZERO,
            chat_visible_start: 0,
            chat_selection: None,
            selected_text: None,
            harness,
            pending_actions: VecDeque::new(),
            menu: None,
            menu_key: None,
            command_menu: false,
            model_picker_open: false,
            command_menu_draft: None,
            placeholder_fill: None,
            prompt_history_index: None,
            prompt_history_draft: None,
            provider_view: None,
            mcp_view: None,
            mcp_refresh: None,
            mcp_signin: None,
            session_view: None,
            branch_view: None,
            provider_data_dir: providers::default_data_dir(),
            config_dir: crate::config::Config::default_dir()
                .unwrap_or_else(|| PathBuf::from(".config/qw")),
            session: SessionManager::in_memory(
                &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            ),
            default_model: None,
            model_choices: Vec::new(),
            model_visibility: ModelVisibility::default(),
            show_hidden_models: false,
            current_model: None,
            tree_view: None,
            focused: true,
            cursor_blink: true,
            cursor_blink_reset: false,
            spinner_frame: 0,
            stream_text_index: None,
            stream_thinking_index: None,
            stream_tool_floor: None,
            pending_tool_saves: HashSet::new(),
            cache_baseline: None,
            goal: Goal::default(),
            goal_evaluation: None,
            goal_pending_eval: false,
            goal_pending_continuation: None,
            goal_last_turn_used_tools: false,
            aside_runs: Vec::new(),
            subagents: crate::subagents::SubagentHub::new(),
            max_subagents: crate::subagents::DEFAULT_MAX_RUNNING_AGENTS,
            max_async_processes: crate::processes::DEFAULT_MAX_PROCESSES,
            subagent_running_count: 0,
            subagent_cost_accounted: 0.0,
            process_running_count: 0,
            subagent_wake_suppressed: false,
            steer_queue: VecDeque::new(),
            follow_up_queue: VecDeque::new(),
            tps: TpsMeter::default(),
            tps_rendered_at: Instant::now(),
            live_tools: HashMap::new(),
            queued_tools: HashSet::new(),
            compaction: None,
            resume_after_compaction: false,
            should_quit: false,
        };
        app.refresh_git_branch();
        app
    }

    pub fn set_chat(&mut self, items: Vec<ChatItem>) {
        self.chat.replace(items);
        self.stream_tool_floor = None;
        self.pending_tool_saves.clear();
        self.reset_tool_expansion_overrides();
    }

    /// Apply configured concurrency limits to the active team and its
    /// background-process table.
    pub fn configure_limits(&mut self, max_subagents: usize, max_async_processes: usize) {
        self.max_subagents = max_subagents;
        self.max_async_processes = max_async_processes;
        self.subagents
            .set_limits(max_subagents, max_async_processes);
    }

    pub fn extend_chat(&mut self, items: impl IntoIterator<Item = ChatItem>) {
        self.chat.extend(items);
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// The prompt cursor blinks while the terminal has focus and stays solid
    /// when it does not. Terminals that do not report focus events are always
    /// treated as focused.
    pub(crate) fn cursor_visible(&self) -> bool {
        !self.focused || self.cursor_blink || self.cursor_over_text()
    }

    /// A cursor positioned over an existing character stays solid so the
    /// character underneath remains visible; only line ends blink.
    fn cursor_over_text(&self) -> bool {
        self.editor
            .text()
            .get(self.editor.cursor()..)
            .and_then(|rest| rest.chars().next())
            .is_some_and(|character| character != '\n' && character != '\r')
    }

    pub(crate) fn set_cursor_blink(&mut self, visible: bool) {
        self.cursor_blink = visible;
    }

    /// Whether a text-editing input arrived since the last check. The runtime
    /// uses this to make the cursor solid and restart its blink interval.
    pub(crate) fn take_cursor_blink_reset(&mut self) -> bool {
        std::mem::take(&mut self.cursor_blink_reset)
    }

    /// Re-read the checked-out branch for the status bar. The `.git` HEAD file
    /// is read directly, so this is cheap enough to poll.
    pub fn refresh_git_branch(&mut self) {
        self.status.git_branch = crate::git::branch(self.session.cwd());
    }

    pub(crate) fn spinner_frame(&self) -> usize {
        self.spinner_frame
    }

    pub(crate) fn advance_spinner(&mut self) {
        if matches!(
            self.status.state,
            SessionState::Working
                | SessionState::Thinking
                | SessionState::Tool
                | SessionState::Compacting
                | SessionState::Evaluating
        ) {
            self.spinner_frame = (self.spinner_frame + 1) % crate::harness::SPINNER_FRAMES.len();
        }
    }

    /// Collect streamed deltas and a completed background provider response.
    pub fn poll_harness(&mut self) {
        while let Some(update) = self.harness.poll_stream() {
            match update {
                StreamUpdate::Text(delta) => {
                    self.status.state = SessionState::Working;
                    self.tps.push_chars(&delta, Instant::now());
                    self.append_stream_delta(&delta);
                }
                StreamUpdate::Thinking(delta) => {
                    self.status.state = SessionState::Thinking;
                    self.tps.push_chars(&delta, Instant::now());
                    self.append_stream_thinking(&delta);
                }
                StreamUpdate::ToolCallProgress(progress) => {
                    self.status.state = SessionState::Working;
                    self.update_stream_tool(progress);
                }
                StreamUpdate::Item(item) => {
                    self.finish_streaming();
                    self.push_stream_item(item);
                    self.follow_bottom();
                }
                StreamUpdate::ToolQueued(item) => {
                    self.goal_last_turn_used_tools = true;
                    self.status.state = SessionState::Tool;
                    self.queue_live_tool(item);
                }
                StreamUpdate::ToolStart(item) => {
                    self.goal_last_turn_used_tools = true;
                    self.status.state = SessionState::Tool;
                    self.start_live_tool(item);
                }
                StreamUpdate::ToolOutput { id, delta } => {
                    self.status.state = SessionState::Tool;
                    self.update_live_tool(&id, &delta);
                }
                StreamUpdate::ToolComplete(item) => {
                    self.complete_live_tool(item);
                    if self.live_tools.is_empty() && self.queued_tools.is_empty() {
                        self.status.state = SessionState::Working;
                    }
                }
                StreamUpdate::Context { tokens, estimated } => {
                    self.status.context_used = tokens;
                    self.status.context_estimated = estimated;
                }
                StreamUpdate::Usage(tokens) => {
                    // The response is complete: any preview left behind by a
                    // dropped call can no longer be adopted by a queued tool.
                    self.discard_stream_tools();
                    self.stream_tool_floor = None;
                    self.flush_pending_tool_saves();
                    let now = Instant::now();
                    self.tps.finish_message(tokens, now);
                    self.refresh_tps(now, true);
                }
                StreamUpdate::QueueDelivered(kind, item) => {
                    self.status.state = SessionState::Working;
                    self.deliver_queued(kind, item);
                }
            }
        }
        if let Some(items) = self.harness.poll_response() {
            let paused_for_compaction = self.harness.take_compaction_pause();
            if items
                .iter()
                .any(|item| matches!(item, ChatItem::Error { .. }))
            {
                self.commit_partial_stream(&items);
                self.abort_live_tools();
                self.restore_queued_drafts();
            } else {
                self.finish_streaming();
                self.discard_stream_tools();
                self.stream_tool_floor = None;
                self.flush_pending_tool_saves();
                if !paused_for_compaction {
                    self.steer_queue.clear();
                    self.follow_up_queue.clear();
                }
            }
            if !paused_for_compaction {
                self.finish_goal_turn(&items);
            }
            for item in items {
                self.push_chat(item);
            }
            if let Some(metrics) = self.harness.take_metrics() {
                self.apply_metrics(metrics);
            }
            self.status.state = if self.chat.is_empty() {
                SessionState::New
            } else {
                SessionState::Done
            };
            self.follow_bottom();
            if paused_for_compaction {
                if !self.start_compaction_with_resume(false, true) {
                    self.run_prompt("");
                }
            } else {
                self.maybe_compact();
            }
        }
        self.tick_live_tool();
        self.refresh_tps(Instant::now(), false);
    }

    fn append_stream_delta(&mut self, delta: &str) {
        if let Some(index) = self.stream_text_index
            && let Some(ChatItem::Assistant(_)) = self.chat.get(index)
        {
            self.chat.update_at(index, |item| {
                if let ChatItem::Assistant(text) = item {
                    text.push_str(delta);
                }
            });
        } else {
            let position = self.stream_end();
            self.insert_stream_item(ChatItem::Assistant(delta.to_owned()));
            self.stream_text_index = Some(position);
        }
        self.clear_selection();
    }

    fn append_stream_thinking(&mut self, delta: &str) {
        if let Some(index) = self.stream_thinking_index
            && let Some(ChatItem::Thinking(_)) = self.chat.get(index)
        {
            self.chat.update_at(index, |item| {
                if let ChatItem::Thinking(thinking) = item {
                    thinking.text.push_str(delta);
                }
            });
        } else {
            let position = self.stream_end();
            self.insert_stream_item(ChatItem::Thinking(crate::chat::Thinking::new(delta)));
            self.stream_thinking_index = Some(position);
        }
        self.clear_selection();
    }

    /// Where streamed text, thinking, and completed items end: before the
    /// response's tool calls, including ones queued as arguments completed.
    fn stream_end(&self) -> usize {
        self.stream_tool_floor.unwrap_or(self.chat.len())
    }

    /// Insert an in-progress or completed streamed item before the response's
    /// tool calls and keep the tool block's position current.
    fn insert_stream_item(&mut self, item: ChatItem) {
        let position = self.stream_end();
        self.chat.insert(position, item);
        if let Some(floor) = self.stream_tool_floor.as_mut() {
            *floor = floor.saturating_add(1).min(self.chat.len());
        }
        self.shift_tool_expansion(position, true);
    }

    /// Keep per-block expansion state attached to the same item when an
    /// earlier chat entry is inserted or removed mid-stream.
    fn shift_tool_expansion(&mut self, position: usize, inserted: bool) {
        let moved = self
            .tool_expansion_overrides
            .drain()
            .filter_map(|(index, expanded)| {
                let index = if inserted {
                    if index >= position { index + 1 } else { index }
                } else if index == position {
                    return None;
                } else if index > position {
                    index - 1
                } else {
                    index
                };
                Some((index, expanded))
            })
            .collect();
        self.tool_expansion_overrides = moved;
        self.tool_click_candidate = self.tool_click_candidate.and_then(|index| {
            if inserted {
                Some(if index >= position { index + 1 } else { index })
            } else if index == position {
                None
            } else {
                Some(if index > position { index - 1 } else { index })
            }
        });
    }

    /// Render a tool call whose arguments are still streaming. Repeated
    /// snapshots update the same entry, and the queued call replaces it.
    fn update_stream_tool(&mut self, progress: providers::ToolCallProgress) {
        let existing = self.chat.iter().position(|item| {
            matches!(item, ChatItem::ToolCallStream { index, .. } if *index == progress.index)
        });
        let added = match existing {
            Some(index) => match &self.chat[index] {
                ChatItem::ToolCallStream { arguments, .. } => progress
                    .arguments
                    .strip_prefix(arguments.as_str())
                    .unwrap_or(&progress.arguments)
                    .to_owned(),
                _ => progress.arguments.clone(),
            },
            None => progress.arguments.clone(),
        };
        if !added.is_empty() {
            self.tps.push_chars(&added, Instant::now());
        }
        match existing {
            Some(index) => {
                self.chat.update_at(index, |item| {
                    if let ChatItem::ToolCallStream {
                        id,
                        name,
                        arguments,
                        ..
                    } = item
                    {
                        id.clone_from(&progress.id);
                        name.clone_from(&progress.name);
                        arguments.clone_from(&progress.arguments);
                    }
                });
            }
            None => {
                if self.stream_tool_floor.is_none() {
                    self.stream_tool_floor = Some(self.chat.len());
                }
                self.chat.push(ChatItem::ToolCallStream {
                    index: progress.index,
                    id: progress.id,
                    name: progress.name,
                    arguments: progress.arguments,
                });
            }
        }
        self.clear_selection();
    }

    /// Position and previous arguments of a streaming tool call preview,
    /// preferring an ID match and otherwise the oldest preview.
    fn find_stream_tool(&self, id: &str) -> Option<(usize, String)> {
        let mut oldest = None;
        for (position, item) in self.chat.iter().enumerate() {
            let ChatItem::ToolCallStream {
                id: stream_id,
                arguments,
                ..
            } = item
            else {
                continue;
            };
            if !id.is_empty() && stream_id == id {
                return Some((position, arguments.clone()));
            }
            if oldest.is_none() {
                oldest = Some((position, arguments.clone()));
            }
        }
        oldest
    }

    /// Remove previews that no queued call adopted.
    fn discard_stream_tools(&mut self) {
        let positions = self
            .chat
            .iter()
            .enumerate()
            .filter_map(|(position, item)| {
                matches!(item, ChatItem::ToolCallStream { .. }).then_some(position)
            })
            .collect::<Vec<_>>();
        if positions.is_empty() {
            return;
        }
        for position in positions.into_iter().rev() {
            self.chat.remove(position);
            self.shift_tool_expansion(position, false);
        }
        self.clear_selection();
    }

    /// Persist a completed streamed item before the response's tool calls.
    fn push_stream_item(&mut self, item: ChatItem) {
        if let Err(error) = self.session.append_message(item.clone()) {
            self.insert_stream_item(ChatItem::Error {
                source: "session".into(),
                body: format!("Session save failed: {error:#}"),
                timing: Timing::new(0, 0),
            });
        }
        self.insert_stream_item(item);
    }

    /// Mark every still-running tool failed and persist its partial output.
    fn abort_live_tools(&mut self) {
        if self.live_tools.is_empty() && self.queued_tools.is_empty() {
            return;
        }
        let queued = std::mem::take(&mut self.queued_tools);
        let running = self
            .live_tools
            .keys()
            .cloned()
            .chain(queued)
            .collect::<HashSet<_>>();
        self.live_tools.clear();
        for id in running {
            if let Some(index) = self.tool_index(&id) {
                let tool = mark_tool_aborted(self.chat[index].clone());
                self.chat.replace_at(index, tool);
                self.pending_tool_saves.insert(id);
            }
        }
        self.flush_pending_tool_saves();
    }

    fn tool_index(&self, id: &str) -> Option<usize> {
        self.chat.iter().rposition(
            |item| matches!(item, ChatItem::ToolCall { id: current, .. } if current == id),
        )
    }

    fn queue_live_tool(&mut self, item: ChatItem) {
        let ChatItem::ToolCall { id, arguments, .. } = &item else {
            self.chat.push(item);
            self.clear_selection();
            return;
        };
        let (id, arguments) = (id.clone(), arguments.clone());
        if !id.is_empty() {
            self.queued_tools.insert(id.clone());
        }
        match self.find_stream_tool(&id) {
            Some((position, streamed)) => {
                // The streamed arguments already fed the TPS window.
                let added = arguments
                    .strip_prefix(streamed.as_str())
                    .unwrap_or(arguments.as_str());
                if !added.is_empty() {
                    self.tps.push_chars(added, Instant::now());
                }
                self.chat.replace_at(position, item);
            }
            None => {
                self.tps.push_chars(&arguments, Instant::now());
                if self.stream_tool_floor.is_none() {
                    self.stream_tool_floor = Some(self.chat.len());
                }
                self.chat.push(item);
            }
        }
        self.clear_selection();
        if self.chat_scroll.offset() == 0 {
            self.chat_scroll.scroll_to_bottom();
        }
    }

    fn start_live_tool(&mut self, item: ChatItem) {
        let ChatItem::ToolCall { id, arguments, .. } = &item else {
            self.chat.push(item);
            self.clear_selection();
            return;
        };
        let (id, arguments) = (id.clone(), arguments.clone());
        if !id.is_empty() && self.queued_tools.remove(&id) {
            self.live_tools.insert(id, Instant::now());
            return;
        }
        if !id.is_empty() {
            self.live_tools.insert(id.clone(), Instant::now());
        }
        match self.find_stream_tool(&id) {
            Some((position, streamed)) => {
                let added = arguments
                    .strip_prefix(streamed.as_str())
                    .unwrap_or(arguments.as_str());
                if !added.is_empty() {
                    self.tps.push_chars(added, Instant::now());
                }
                self.chat.replace_at(position, item);
            }
            None => {
                self.tps.push_chars(&arguments, Instant::now());
                if self.stream_tool_floor.is_none() {
                    self.stream_tool_floor = Some(self.chat.len());
                }
                self.chat.push(item);
            }
        }
        self.clear_selection();
        if self.chat_scroll.offset() == 0 {
            self.chat_scroll.scroll_to_bottom();
        }
    }

    fn tick_live_tool(&mut self) {
        for (id, started) in &self.live_tools {
            let Some(index) = self.tool_index(id) else {
                continue;
            };
            let elapsed = started.elapsed();
            self.chat.update_at(index, |item| {
                if let ChatItem::ToolCall { timing, .. } = item {
                    timing.current = elapsed;
                }
            });
        }
    }

    fn update_live_tool(&mut self, live_id: &str, delta: &str) {
        let Some(index) = self.tool_index(live_id) else {
            return;
        };
        let elapsed = self.live_tools.get(live_id).map(Instant::elapsed);
        self.chat.update_at(index, |item| {
            if let ChatItem::ToolCall { result, timing, .. } = item {
                if let Some(elapsed) = elapsed {
                    timing.current = elapsed;
                }
                result.push_str(delta);
                trim_live_tool_output(result);
            }
        });
        self.clear_selection();
    }

    fn complete_live_tool(&mut self, item: ChatItem) {
        let ChatItem::ToolCall { id, .. } = &item else {
            self.push_chat(item);
            return;
        };
        let was_running = self.live_tools.remove(id).is_some();
        let was_queued = self.queued_tools.remove(id);
        if (was_running || was_queued)
            && let Some(index) = self.tool_index(id)
        {
            self.pending_tool_saves.insert(id.clone());
            self.chat.replace_at(index, item);
            self.flush_pending_tool_saves();
            self.clear_selection();
            if self.chat_scroll.offset() == 0 {
                self.chat_scroll.scroll_to_bottom();
            }
        } else {
            self.push_chat(item);
        }
    }

    fn finish_streaming(&mut self) {
        self.take_streaming();
    }

    fn take_streaming(&mut self) -> [Option<ChatItem>; 2] {
        let mut indexes = [
            self.stream_thinking_index.take(),
            self.stream_text_index.take(),
        ];
        let mut removal_order = [0, 1];
        removal_order.sort_by_key(|&slot| std::cmp::Reverse(indexes[slot]));
        let mut items = [None, None];
        for slot in removal_order {
            if let Some(index) = indexes[slot].take() {
                let removed = self.chat.remove(index);
                if removed.is_some() {
                    self.shift_tool_expansion(index, false);
                    if let Some(floor) = self.stream_tool_floor.as_mut()
                        && index < *floor
                    {
                        *floor = floor.saturating_sub(1);
                    }
                }
                items[slot] = removed;
            }
        }
        self.clear_selection();
        items
    }

    fn commit_partial_stream(&mut self, completed: &[ChatItem]) {
        self.discard_stream_tools();
        for item in self.take_streaming().into_iter().flatten() {
            let missing = match &item {
                ChatItem::Thinking(thinking) => {
                    !thinking.text.trim().is_empty()
                        && !completed
                            .iter()
                            .any(|item| matches!(item, ChatItem::Thinking(_)))
                }
                ChatItem::Assistant(text) => {
                    !text.trim().is_empty()
                        && !completed
                            .iter()
                            .any(|item| matches!(item, ChatItem::Assistant(_)))
                }
                _ => false,
            };
            if missing {
                self.push_stream_item(item);
            }
        }
        self.stream_tool_floor = None;
        self.flush_pending_tool_saves();
    }

    /// Persist only the completed prefix of this batch, in transcript order.
    /// Providers may reuse IDs in later rounds, so look up each ID from the end.
    fn flush_pending_tool_saves(&mut self) {
        if self.stream_tool_floor.is_some() || self.pending_tool_saves.is_empty() {
            return;
        }
        let first_unfinished = self
            .live_tools
            .keys()
            .chain(&self.queued_tools)
            .filter_map(|id| self.tool_index(id))
            .min()
            .unwrap_or(self.chat.len());
        let mut ready = self
            .pending_tool_saves
            .iter()
            .filter_map(|id| self.tool_index(id))
            .filter(|&index| index < first_unfinished)
            .collect::<Vec<_>>();
        ready.sort_unstable();
        for index in ready {
            let item = self.chat[index].clone();
            if let ChatItem::ToolCall { id, .. } = &item {
                self.pending_tool_saves.remove(id);
            }
            if let Err(error) = self.session.append_message(item) {
                self.chat.push(ChatItem::Error {
                    source: "session".into(),
                    body: format!("Session save failed: {error:#}"),
                    timing: Timing::new(0, 0),
                });
            }
        }
    }

    fn stop_compaction(&mut self) {
        self.compaction = None;
        if std::mem::take(&mut self.resume_after_compaction) {
            self.harness.cancel();
            self.restore_queued_drafts();
            self.pause_interrupted_goal("compaction interrupted the turn");
        }
        self.status.state = SessionState::Done;
    }

    pub fn poll_compaction(&mut self) {
        let Some(receiver) = &self.compaction else {
            return;
        };
        match receiver.try_recv() {
            Ok(run) => {
                self.compaction = None;
                match run.outcome {
                    Ok(outcome) => self.apply_compaction(
                        outcome,
                        run.preparation,
                        run.model,
                        run.system_prompt,
                    ),
                    Err(error) => {
                        self.stop_compaction();
                        self.push_chat(ChatItem::Error {
                            source: "compaction".into(),
                            body: format!("Compaction failed: {error:#}"),
                            timing: Timing::new(0, 0),
                        });
                    }
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.stop_compaction();
                self.push_chat(ChatItem::Error {
                    source: "compaction".into(),
                    body: "Compaction ended unexpectedly.".into(),
                    timing: Timing::new(0, 0),
                });
            }
        }
    }

    /// Connect enabled MCP servers in the background at startup, so HTTP
    /// servers run the standard initialize/tools-list discovery immediately.
    pub fn warm_mcp_connections(&mut self) {
        self.start_mcp_connect_all();
    }

    pub(crate) fn open_mcp_view(&mut self) {
        let data_dir = self.provider_data_dir.clone();
        let config_dir = self.config_dir.clone();
        let cwd = self.session.cwd().to_owned();
        let mut view = McpView::open(&config_dir, &data_dir, &cwd);
        if let Some(error) = view.snapshot.errors.first() {
            view.message = Some(format!("Config error: {error}"));
        }
        self.mcp_view = Some(view);
        self.start_mcp_connect_all();
    }

    fn start_mcp_connect_all(&mut self) {
        let data_dir = self.provider_data_dir.clone();
        let config_dir = self.config_dir.clone();
        let cwd = self.session.cwd().to_owned();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            crate::mcp::connect_all(&data_dir, &config_dir, &cwd);
            let _ = sender.send(Ok(String::new()));
        });
        self.mcp_refresh = Some(receiver);
    }

    fn start_mcp_refresh_all(&mut self) {
        let data_dir = self.provider_data_dir.clone();
        let config_dir = self.config_dir.clone();
        let cwd = self.session.cwd().to_owned();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let result = match crate::mcp::reconnect_all(&data_dir, &config_dir, &cwd) {
                Ok(()) => Ok(String::new()),
                Err(error) => Err(error),
            };
            let _ = sender.send(result);
        });
        self.mcp_refresh = Some(receiver);
    }

    fn start_mcp_reconnect(&mut self, name: String) {
        let data_dir = self.provider_data_dir.clone();
        let config_dir = self.config_dir.clone();
        let cwd = self.session.cwd().to_owned();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let result = match crate::mcp::reconnect(&data_dir, &config_dir, &cwd, &name) {
                Ok(()) => Ok(format!("Reconnected {name}")),
                Err(error) => Err(error),
            };
            let _ = sender.send(result);
        });
        self.mcp_refresh = Some(receiver);
    }

    fn reload_mcp_view(&mut self) {
        let data_dir = self.provider_data_dir.clone();
        let config_dir = self.config_dir.clone();
        let cwd = self.session.cwd().to_owned();
        if let Some(view) = &mut self.mcp_view {
            view.reload(&config_dir, &data_dir, &cwd);
        }
    }

    pub fn poll_mcp(&mut self) {
        self.poll_mcp_refresh();
        self.poll_mcp_signin();
    }

    fn poll_mcp_refresh(&mut self) {
        let Some(receiver) = self.mcp_refresh.as_ref() else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Ok(String::new()),
            Err(TryRecvError::Empty) => {
                self.reload_mcp_view();
                return;
            }
        };
        self.mcp_refresh = None;
        self.reload_mcp_view();
        if let Some(view) = &mut self.mcp_view {
            match result {
                Ok(message) if !message.is_empty() => view.message = Some(message),
                Err(error) => view.message = Some(format!("MCP error: {error}")),
                _ => {}
            }
        }
    }

    fn poll_mcp_signin(&mut self) {
        let mut url_event = None;
        let mut finished = None;
        if let Some(job) = &self.mcp_signin {
            match job.receiver.try_recv() {
                Ok(mcp::oauth::SignInEvent::AuthorizationUrl(url)) => url_event = Some(url),
                Ok(mcp::oauth::SignInEvent::Finished(result)) => {
                    finished = Some((job.server.clone(), result))
                }
                Err(TryRecvError::Disconnected) => {
                    finished = Some((job.server.clone(), Err("Sign-in ended unexpectedly".into())))
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(url) = url_event
            && let Some(view) = &mut self.mcp_view
        {
            if let Some(login) = &mut view.login {
                login.url = Some(url);
                login.input = Some(String::new());
            }
            view.message = Some("Approve access in your browser".into());
        }
        if let Some((server, result)) = finished {
            self.mcp_signin = None;
            let cwd = self.session.cwd().to_owned();
            let data_dir = self.provider_data_dir.clone();
            let config_dir = self.config_dir.clone();
            if let Some(view) = &mut self.mcp_view {
                view.login = None;
                view.message = Some(match &result {
                    Ok(message) => message.clone(),
                    Err(error) if error == "Sign-in cancelled" => "Sign-in cancelled".into(),
                    Err(error) => format!("Sign-in failed: {error}"),
                });
                view.reload(&config_dir, &data_dir, &cwd);
            }
            if result.is_ok() {
                self.start_mcp_reconnect(server);
            }
        }
    }

    fn start_mcp_sign_in(&mut self, name: String) {
        let data_dir = self.provider_data_dir.clone();
        let config_dir = self.config_dir.clone();
        let cwd = self.session.cwd().to_owned();
        let server = match mcp::find_server(&config_dir, &cwd, &name) {
            Ok(server) => server,
            Err(error) => {
                if let Some(view) = &mut self.mcp_view {
                    view.message = Some(format!("Sign-in failed: {error:#}"));
                }
                return;
            }
        };
        let challenge = self
            .mcp_view
            .as_ref()
            .and_then(|view| view.selected())
            .and_then(|status| match &status.state {
                mcp::StatusState::NeedsAuth(challenge) => Some(challenge.clone()),
                _ => None,
            });
        let control = Arc::new(Mutex::new(mcp::oauth::SignInControl::default()));
        let worker_control = Arc::clone(&control);
        let (sender, receiver) = mpsc::channel();
        let worker_data = data_dir;
        std::thread::spawn(move || {
            mcp::oauth::run_sign_in(
                &worker_data,
                &server,
                challenge,
                mcp::oauth::SignInOptions::default(),
                worker_control,
                sender,
            );
        });
        self.mcp_signin = Some(McpSignInJob {
            server: name.clone(),
            control,
            receiver,
        });
        if let Some(view) = &mut self.mcp_view {
            view.login = Some(McpLogin {
                server: name,
                url: None,
                input: Some(String::new()),
            });
            view.message = Some("Starting OAuth sign-in…".into());
        }
    }

    fn cancel_mcp_sign_in(&mut self) {
        if let Some(job) = &self.mcp_signin
            && let Ok(mut control) = job.control.lock()
        {
            control.cancelled = true;
        }
        self.mcp_signin = None;
        if let Some(view) = &mut self.mcp_view {
            view.login = None;
            view.message = Some("Sign-in cancelled".into());
        }
    }

    fn handle_mcp_login_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.cancel_mcp_sign_in();
            }
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cancel_mcp_sign_in();
            }
            KeyCode::Enter => {
                let input = self
                    .mcp_view
                    .as_mut()
                    .and_then(|view| view.login.as_mut())
                    .and_then(|login| login.input.as_mut())
                    .map(std::mem::take)
                    .unwrap_or_default();
                let input = input.trim().to_owned();
                if input.is_empty() {
                    return;
                }
                if let Some(job) = &self.mcp_signin
                    && let Ok(mut control) = job.control.lock()
                {
                    control.pasted_redirect = Some(input);
                }
                if let Some(view) = &mut self.mcp_view {
                    view.message = Some("Completing sign-in…".into());
                }
            }
            KeyCode::Backspace => {
                if let Some(input) = self
                    .mcp_view
                    .as_mut()
                    .and_then(|view| view.login.as_mut())
                    .and_then(|login| login.input.as_mut())
                {
                    pop_grapheme(input);
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(input) = self
                    .mcp_view
                    .as_mut()
                    .and_then(|view| view.login.as_mut())
                    .and_then(|login| login.input.as_mut())
                {
                    input.clear();
                }
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(input) = self
                    .mcp_view
                    .as_mut()
                    .and_then(|view| view.login.as_mut())
                    .and_then(|login| login.input.as_mut())
                {
                    input.push(character);
                }
            }
            _ => {}
        }
    }

    fn handle_mcp_add_key(&mut self, key: KeyEvent) {
        let escape = key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('g') && key.modifiers.contains(KeyModifiers::CONTROL));
        if escape {
            if let Some(view) = &mut self.mcp_view {
                view.add = None;
            }
            return;
        }
        if key.code == KeyCode::Enter {
            self.submit_mcp_add();
            return;
        }
        let Some(view) = &mut self.mcp_view else {
            return;
        };
        let Some(form) = &mut view.add else {
            return;
        };
        match key.code {
            KeyCode::Up | KeyCode::BackTab => form.move_field(false),
            KeyCode::Down | KeyCode::Tab => form.move_field(true),
            KeyCode::Left | KeyCode::Right => {
                if form.selected_field().is_toggle() {
                    form.toggle();
                }
            }
            KeyCode::Backspace => form.pop_text(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                form.clear_text()
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                form.push_text(&character.to_string());
            }
            _ => {}
        }
    }

    fn submit_mcp_add(&mut self) {
        let data_dir = self.provider_data_dir.clone();
        let config_dir = self.config_dir.clone();
        let cwd = self.session.cwd().to_owned();
        let Some(form) = self.mcp_view.as_ref().and_then(|view| view.add.clone()) else {
            return;
        };
        let result = build_new_server(&form).and_then(|new| {
            let name = new.name.clone();
            mcp::config::add_server(&config_dir, &cwd, &new).map(|path| (name, path))
        });
        match result {
            Ok((name, path)) => {
                if let Some(view) = &mut self.mcp_view {
                    view.add = None;
                    view.reload(&config_dir, &data_dir, &cwd);
                    if let Some(index) = view
                        .snapshot
                        .servers
                        .iter()
                        .position(|status| status.name == name)
                    {
                        view.selected = index;
                    }
                    view.message = Some(format!("Added {name} to {}", path.display()));
                }
                self.start_mcp_connect_all();
            }
            Err(error) => {
                if let Some(form) = self.mcp_view.as_mut().and_then(|view| view.add.as_mut()) {
                    form.error = Some(format!("{error:#}"));
                }
            }
        }
    }

    fn handle_mcp_tools_key(&mut self, key: KeyEvent) {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                if let Some(view) = &mut self.mcp_view {
                    view.tool_selection = None;
                }
            }
            KeyCode::Up => {
                if let Some(view) = &mut self.mcp_view {
                    view.move_tool_selection(false, 1);
                }
            }
            KeyCode::Down => {
                if let Some(view) = &mut self.mcp_view {
                    view.move_tool_selection(true, 1);
                }
            }
            KeyCode::PageUp => {
                if let Some(view) = &mut self.mcp_view {
                    view.move_tool_selection(false, 5);
                }
            }
            KeyCode::PageDown => {
                if let Some(view) = &mut self.mcp_view {
                    view.move_tool_selection(true, 5);
                }
            }
            KeyCode::Home => {
                if let Some(view) = &mut self.mcp_view {
                    view.tool_selection = Some(0);
                }
            }
            KeyCode::End => {
                if let Some(view) = &mut self.mcp_view {
                    view.tool_selection = Some(view.tools().len().saturating_sub(1));
                }
            }
            KeyCode::Enter => {
                self.open_mcp_tool_edit(0);
            }
            KeyCode::Char('n' | 'N' | 'r' | 'R') if plain => {
                self.open_mcp_tool_edit(0);
            }
            KeyCode::Char('d' | 'D') if plain => {
                self.open_mcp_tool_edit(1);
            }
            KeyCode::Char('e' | 'E') if plain => {
                self.open_mcp_tool_edit(0);
            }
            KeyCode::Char('m' | 'M') if plain => {
                self.toggle_mcp_tool_prefix(true);
            }
            KeyCode::Char('p' | 'P') if plain => {
                self.toggle_mcp_tool_prefix(false);
            }
            KeyCode::Char('x') | KeyCode::Char('X') if plain => {
                let Some((status_name, tool_name)) = self.mcp_view.as_ref().and_then(|view| {
                    view.selected()
                        .zip(view.selected_tool())
                        .map(|(status, tool)| (status.name.clone(), tool.name.clone()))
                }) else {
                    return;
                };
                let config_dir = &self.config_dir;
                let data_dir = &self.provider_data_dir;
                let cwd = self.session.cwd();
                let message =
                    match mcp::cycle_tool_exposure(config_dir, cwd, &status_name, &tool_name) {
                        Ok(exposure) => {
                            format!("Tool {} exposure: {}", tool_name, exposure.as_str())
                        }
                        Err(error) => format!("Could not change tool exposure: {error:#}"),
                    };
                if let Some(view) = &mut self.mcp_view {
                    view.reload(config_dir, data_dir, cwd);
                    view.message = Some(message);
                }
            }
            _ => {}
        }
    }

    fn open_mcp_tool_edit(&mut self, field: usize) {
        let Some((server, tool)) = self.mcp_view.as_ref().and_then(|view| {
            view.selected()
                .zip(view.selected_tool())
                .map(|(status, tool)| (status.name.clone(), tool.name.clone()))
        }) else {
            return;
        };
        let cwd = self.session.cwd();
        let existing = mcp::find_server(&self.config_dir, cwd, &server)
            .ok()
            .and_then(|config| config.tool_override(&tool).cloned())
            .unwrap_or_default();
        let mcp_prefix = existing.mcp_prefix_enabled();
        let provider_prefix = existing.provider_prefix_enabled();
        if let Some(view) = &mut self.mcp_view {
            view.tool_edit = Some(McpToolEdit {
                server,
                tool: tool.clone(),
                field: field.min(3),
                name: existing.name.unwrap_or(tool),
                description: existing.description.unwrap_or_default(),
                mcp_prefix,
                provider_prefix,
                error: None,
            });
            view.message = None;
        }
    }

    fn toggle_mcp_tool_prefix(&mut self, mcp_prefix: bool) {
        let Some((server, tool)) = self.mcp_view.as_ref().and_then(|view| {
            view.selected()
                .zip(view.selected_tool())
                .map(|(status, tool)| (status.name.clone(), tool.name.clone()))
        }) else {
            return;
        };
        let cwd = self.session.cwd();
        let existing = mcp::find_server(&self.config_dir, cwd, &server)
            .ok()
            .and_then(|config| config.tool_override(&tool).cloned())
            .unwrap_or_default();
        let mcp = if mcp_prefix {
            !existing.mcp_prefix_enabled()
        } else {
            existing.mcp_prefix_enabled()
        };
        let provider = if mcp_prefix {
            existing.provider_prefix_enabled()
        } else {
            !existing.provider_prefix_enabled()
        };
        let message =
            match mcp::set_tool_prefixes(&self.config_dir, cwd, &server, &tool, mcp, provider) {
                Ok(()) => format!(
                    "Tool {} prefixes: mcp__ {}, provider__ {}",
                    tool,
                    if mcp { "on" } else { "off" },
                    if provider { "on" } else { "off" }
                ),
                Err(error) => format!("Could not change tool prefixes: {error:#}"),
            };
        if let Some(view) = &mut self.mcp_view {
            view.reload(&self.config_dir, &self.provider_data_dir, cwd);
            view.message = Some(message);
        }
    }

    fn handle_mcp_tool_edit_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            if let Some(view) = &mut self.mcp_view {
                view.tool_edit = None;
            }
            return;
        }
        if key.code == KeyCode::Enter {
            self.submit_mcp_tool_edit();
            return;
        }
        let Some(edit) = self
            .mcp_view
            .as_mut()
            .and_then(|view| view.tool_edit.as_mut())
        else {
            return;
        };
        match key.code {
            KeyCode::Up | KeyCode::BackTab => {
                edit.field = edit.field.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Tab => {
                edit.field = (edit.field + 1) % 4;
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if edit.field >= 2 => {
                if edit.field == 2 {
                    edit.mcp_prefix = !edit.mcp_prefix;
                } else {
                    edit.provider_prefix = !edit.provider_prefix;
                }
            }
            KeyCode::Backspace if edit.field == 0 => pop_grapheme(&mut edit.name),
            KeyCode::Backspace if edit.field == 1 => pop_grapheme(&mut edit.description),
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL) && edit.field == 0 =>
            {
                edit.name.clear();
            }
            KeyCode::Char('u')
                if key.modifiers.contains(KeyModifiers::CONTROL) && edit.field == 1 =>
            {
                edit.description.clear();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if edit.field == 0 {
                    edit.name.push(character);
                } else if edit.field == 1 {
                    edit.description.push(character);
                } else {
                    return;
                }
            }
            _ => return,
        }
        edit.error = None;
    }

    fn submit_mcp_tool_edit(&mut self) {
        let Some(edit) = self
            .mcp_view
            .as_ref()
            .and_then(|view| view.tool_edit.clone())
        else {
            return;
        };
        let name = edit.name.trim();
        let name = (!name.is_empty() && name != edit.tool).then_some(name);
        let description = edit.description.trim();
        let description = (!description.is_empty()).then_some(description);
        let cwd = self.session.cwd();
        let result = mcp::set_tool_override_with_prefixes(
            &self.config_dir,
            cwd,
            &edit.server,
            &edit.tool,
            name,
            description,
            edit.mcp_prefix,
            edit.provider_prefix,
        );
        match result {
            Ok(()) => {
                if let Some(view) = &mut self.mcp_view {
                    view.tool_edit = None;
                    view.reload(&self.config_dir, &self.provider_data_dir, cwd);
                    view.message = Some(format!("Updated tool {}", edit.tool));
                }
            }
            Err(error) => {
                if let Some(edit) = self
                    .mcp_view
                    .as_mut()
                    .and_then(|view| view.tool_edit.as_mut())
                {
                    edit.error = Some(format!("{error:#}"));
                }
            }
        }
    }

    fn handle_mcp_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if self.mcp_signin.is_some() {
                self.cancel_mcp_sign_in();
            }
            self.mcp_view = None;
            return;
        }
        if self
            .mcp_view
            .as_ref()
            .is_some_and(|view| view.add.is_some())
        {
            self.handle_mcp_add_key(key);
            return;
        }
        if self
            .mcp_view
            .as_ref()
            .is_some_and(|view| view.login.is_some())
        {
            self.handle_mcp_login_key(key);
            return;
        }
        if self
            .mcp_view
            .as_ref()
            .is_some_and(|view| view.tool_edit.is_some())
        {
            self.handle_mcp_tool_edit_key(key);
            return;
        }
        if key.code == KeyCode::Char('g') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.mcp_view = None;
            return;
        }
        if self
            .mcp_view
            .as_ref()
            .is_some_and(|view| view.tool_selection.is_some())
        {
            self.handle_mcp_tools_key(key);
            return;
        }
        let config_dir = self.config_dir.clone();
        let data_dir = self.provider_data_dir.clone();
        let cwd = self.session.cwd().to_owned();
        let detail = self.mcp_view.as_ref().is_some_and(|view| view.detail);
        match key.code {
            KeyCode::Esc => {
                if detail {
                    if let Some(view) = self.mcp_view.as_mut() {
                        view.detail = false;
                        view.scroll = 0;
                    }
                } else {
                    self.mcp_view = None;
                }
                return;
            }
            KeyCode::Char('t') if detail && key.modifiers.is_empty() => {
                if let Some(view) = self.mcp_view.as_mut()
                    && view.selected().is_some()
                {
                    view.tool_selection = Some(0);
                    view.message = None;
                }
                return;
            }
            KeyCode::Up => {
                if let Some(view) = self.mcp_view.as_mut() {
                    if view.detail {
                        view.scroll = view.scroll.saturating_sub(1);
                    } else {
                        view.select(false);
                    }
                }
                return;
            }
            KeyCode::Down => {
                if let Some(view) = self.mcp_view.as_mut() {
                    if view.detail {
                        view.scroll = view.scroll.saturating_add(1);
                    } else {
                        view.select(true);
                    }
                }
                return;
            }
            KeyCode::PageUp => {
                if let Some(view) = self.mcp_view.as_mut() {
                    if view.detail {
                        view.scroll = view.scroll.saturating_sub(5);
                    } else {
                        view.select_page(false);
                    }
                }
                return;
            }
            KeyCode::PageDown => {
                if let Some(view) = self.mcp_view.as_mut() {
                    if view.detail {
                        view.scroll = view.scroll.saturating_add(5);
                    } else {
                        view.select_page(true);
                    }
                }
                return;
            }
            KeyCode::Home => {
                if let Some(view) = self.mcp_view.as_mut() {
                    if view.detail {
                        view.scroll = 0;
                    } else if !view.snapshot.servers.is_empty() {
                        view.selected = 0;
                        view.scroll = 0;
                    }
                }
                return;
            }
            KeyCode::End => {
                if let Some(view) = self.mcp_view.as_mut() {
                    if view.detail {
                        view.scroll = usize::MAX;
                    } else if !view.snapshot.servers.is_empty() {
                        view.selected = view.snapshot.servers.len() - 1;
                        view.scroll = 0;
                    }
                }
                return;
            }
            KeyCode::Enter => {
                if let Some(view) = self.mcp_view.as_mut() {
                    view.detail = !view.detail;
                    view.scroll = 0;
                }
                return;
            }
            _ => {}
        }

        if key.code == KeyCode::Char('a') {
            if let Some(view) = &mut self.mcp_view {
                view.add = Some(McpAddForm::default());
                view.login = None;
                view.message = None;
            }
            return;
        }

        let selected = self
            .mcp_view
            .as_ref()
            .and_then(|view| view.selected().cloned());
        let Some(status) = selected else {
            return;
        };
        let mut message = None;
        match key.code {
            KeyCode::Char('e') | KeyCode::Char('E') => {
                let enabled = !status.enabled;
                message = Some(
                    match mcp::set_enabled(&config_dir, &cwd, &status.name, enabled) {
                        Ok(()) => format!(
                            "{} {}",
                            status.name,
                            if enabled { "enabled" } else { "disabled" }
                        ),
                        Err(error) => format!("Could not change server: {error:#}"),
                    },
                );
                if enabled {
                    self.start_mcp_connect_all();
                }
            }
            KeyCode::Char('x') | KeyCode::Char('X') => {
                message = Some(match mcp::cycle_exposure(&config_dir, &cwd, &status.name) {
                    Ok(exposure) => {
                        format!("{} server exposure: {}", status.name, exposure.as_str())
                    }
                    Err(error) => format!("Could not change server exposure: {error:#}"),
                });
            }
            KeyCode::Char('l') => {
                if !status.oauth {
                    message = Some(format!(
                        "{} does not use OAuth (only HTTP servers without an Authorization header or auth do)",
                        status.name
                    ));
                } else if self.mcp_signin.is_some() {
                    message = Some("A sign-in is already in progress".into());
                } else {
                    self.start_mcp_sign_in(status.name.clone());
                    message = Some(format!("Starting OAuth sign-in for {}…", status.name));
                }
            }
            KeyCode::Char('L') => {
                if !status.oauth {
                    message = Some(format!("{} does not use OAuth", status.name));
                } else {
                    message = Some(
                        match mcp::logout(&data_dir, &config_dir, &cwd, &status.name) {
                            Ok(true) => {
                                if status.enabled {
                                    self.start_mcp_reconnect(status.name.clone());
                                }
                                format!("Signed out of {}", status.name)
                            }
                            Ok(false) => format!("No stored credentials for {}", status.name),
                            Err(error) => format!("Could not sign out: {error:#}"),
                        },
                    );
                }
            }
            KeyCode::Char('r') => {
                if !status.enabled {
                    message = Some(format!("{} is disabled; press e to enable it", status.name));
                } else {
                    self.start_mcp_reconnect(status.name.clone());
                    message = Some(format!("Reconnecting {}…", status.name));
                }
            }
            KeyCode::Char('R') => {
                message = Some("Reloading MCP servers…".into());
                self.start_mcp_refresh_all();
            }
            _ => {}
        }
        if let Some(view) = self.mcp_view.as_mut() {
            view.reload(&config_dir, &data_dir, &cwd);
            view.message = message.or(view.message.take());
        }
    }

    fn maybe_compact(&mut self) {
        if self.compaction.is_some() || self.status.state != SessionState::Done {
            return;
        }
        let budget = self
            .current_model
            .as_ref()
            .and_then(compaction::CompactionBudget::from_model)
            .or_else(|| compaction::CompactionBudget::from_window(self.status.context_limit));
        let Some(budget) = budget else {
            return;
        };
        if budget.should_compact(self.status.context_used) {
            self.start_compaction(false);
        }
    }

    pub(crate) fn start_compaction(&mut self, manual: bool) -> bool {
        self.start_compaction_with_resume(manual, false)
    }

    fn start_compaction_with_resume(&mut self, manual: bool, resume: bool) -> bool {
        if self.compaction.is_some() {
            if manual {
                self.chat.push(ChatItem::System {
                    name: "compaction".into(),
                    params: String::new(),
                    body: "Compaction is already running.".into(),
                    timing: Timing::new(0, 0),
                });
            }
            return false;
        }
        if self.harness.is_running() {
            if !manual {
                return false;
            }
            self.interrupt_run();
        }
        let Some(model) = self.current_model.clone() else {
            if manual {
                self.push_chat(ChatItem::Error {
                    source: "compaction".into(),
                    body: "Select a model before compacting.".into(),
                    timing: Timing::new(0, 0),
                });
            }
            return false;
        };
        let keep_recent = compaction::CompactionBudget::from_model(&model)
            .map_or(compaction::KEEP_RECENT_TOKENS, |budget| {
                budget.keep_recent_tokens
            });
        let Some(preparation) = self.session.prepare_compaction(keep_recent) else {
            if manual {
                self.push_chat(ChatItem::System {
                    name: "compaction".into(),
                    params: String::new(),
                    body: "Nothing to compact (session too small).".into(),
                    timing: Timing::new(0, 0),
                });
            }
            return false;
        };
        let cwd = self.session.cwd().to_owned();
        let data_dir = self.provider_data_dir.clone();
        let system_prompt = crate::system_prompt::build(&cwd, &data_dir);
        let thinking_level = self.status.thinking_level.clone();
        let session_id = format!("{}-compact", self.session.id());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let result = compaction::summarize(
                &data_dir,
                &model,
                &session_id,
                &preparation,
                &thinking_level,
            );
            let _ = sender.send(CompactionRun {
                outcome: result,
                preparation,
                model,
                system_prompt,
            });
        });
        self.compaction = Some(receiver);
        self.resume_after_compaction = resume;
        self.status.state = SessionState::Compacting;
        true
    }

    fn apply_compaction(
        &mut self,
        outcome: CompactionOutcome,
        preparation: CompactionPreparation,
        model: ModelChoice,
        system_prompt: String,
    ) {
        self.record_auxiliary_cost(outcome.usage.cost_usd(&model));
        if let Err(error) = self.session.append_compaction(
            &outcome.summary,
            &preparation.first_kept_entry_id,
            preparation.tokens_before,
            outcome.details,
            Some(&system_prompt),
        ) {
            self.stop_compaction();
            self.push_chat(ChatItem::Error {
                source: "compaction".into(),
                body: format!("Could not save compaction: {error:#}"),
                timing: Timing::new(0, 0),
            });
            return;
        }
        // This is still the same branch: keep its goal, asides and worker team.
        self.set_chat(self.session.chat_items_with_context());
        self.clear_selection();
        self.reset_prompt_history();
        self.cache_baseline = None;
        self.status.cache_hit_rate = None;
        (self.status.context_used, self.status.context_estimated) = self.session.context_usage();
        self.status.state = SessionState::Done;
        self.chat_scroll.scroll_to_bottom();
        if std::mem::take(&mut self.resume_after_compaction) {
            self.run_prompt("");
        }
    }

    /// Add a runtime-produced item. ChatScroll preserves the current anchor
    /// when scrolled and continues following output when at the bottom.
    pub fn push_chat_item(&mut self, item: ChatItem) {
        self.push_chat(item);
    }

    pub fn show_error(&mut self, message: impl Into<String>) {
        self.push_chat(ChatItem::Error {
            source: "external editor".into(),
            body: message.into(),
            timing: crate::chat::Timing::new(0, 0),
        });
        self.follow_bottom();
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.selected_text.as_deref()
    }

    pub fn take_action(&mut self) -> Option<AppAction> {
        self.pending_actions.pop_front()
    }

    pub fn menu(&self) -> Option<&Menu> {
        self.menu.as_ref()
    }

    /// Persist/stop the current team and load the team bound to the active
    /// session branch, if any.
    fn reload_subagents_for_current_session(&mut self) {
        self.subagents.shutdown();
        let tree_id = if self.session.is_persisted() {
            self.session.agent_tree_id()
        } else {
            None
        };
        let mut loaded = None;
        self.subagent_cost_accounted = 0.0;
        if let Some(tree_id) = tree_id {
            let session_dir = self
                .session
                .file()
                .and_then(Path::parent)
                .map(Path::to_owned)
                .unwrap_or_else(|| self.provider_data_dir.clone());
            match crate::subagents::SubagentHub::open(&session_dir, &tree_id, self.session.id()) {
                Ok(hub) => {
                    if let Some(loaded_tree) = hub.tree_id()
                        && loaded_tree != tree_id
                        && let Err(error) = self.session.set_agent_tree_id(&loaded_tree)
                    {
                        self.chat.push(ChatItem::Error {
                            source: "subagents".into(),
                            body: format!("Could not bind forked agent tree: {error:#}"),
                            timing: Timing::new(0, 0),
                        });
                    }
                    self.subagent_cost_accounted = hub.accounted_cost_usd();
                    loaded = Some(hub);
                }
                Err(error) => {
                    self.chat.push(ChatItem::Error {
                        source: "subagents".into(),
                        body: format!("Could not load agent tree: {error:#}"),
                        timing: Timing::new(0, 0),
                    });
                }
            }
        }
        self.subagents = loaded.unwrap_or_else(crate::subagents::SubagentHub::new);
        self.subagents
            .set_limits(self.max_subagents, self.max_async_processes);
        self.subagent_running_count = 0;
        self.process_running_count = 0;
        self.subagent_wake_suppressed = false;
        self.sync_active_modes();
    }

    /// Ensure a persisted root has an agent tree marker before its model run.
    fn ensure_agent_tree(&mut self) {
        if !self.session.is_persisted() {
            return;
        }
        match self.session.agent_tree_id() {
            Some(tree_id) => {
                if self.subagents.tree_id().as_deref() != Some(tree_id.as_str()) {
                    self.reload_subagents_for_current_session();
                }
            }
            None => match self.session.begin_agent_tree() {
                Ok(_) => self.reload_subagents_for_current_session(),
                Err(error) => {
                    self.chat.push(ChatItem::Error {
                        source: "subagents".into(),
                        body: format!("Could not initialize agent tree: {error:#}"),
                        timing: Timing::new(0, 0),
                    });
                }
            },
        }
    }

    /// Replace the active session and restore its chat, model, and thinking state.
    pub fn install_session(&mut self, session: SessionManager) {
        if self.session.cwd() != session.cwd() {
            self.session.release_workspace(&self.provider_data_dir);
        }
        let previous_session_id = self.session.id().to_owned();
        let previous_tree_id = self.subagents.tree_id();
        let target_tree_id = if session.is_persisted() {
            session.agent_tree_id()
        } else {
            None
        };
        let switched_tree = session.id() != previous_session_id
            || target_tree_id.is_none()
            || target_tree_id != previous_tree_id;
        self.reset_prompt_history();
        self.harness.cancel();
        self.compaction = None;
        self.resume_after_compaction = false;
        self.finish_streaming();
        self.live_tools.clear();
        self.queued_tools.clear();
        let items = session.chat_items_with_context();
        let model = session.model();
        let thinking = session.thinking_level();
        if self.session.cwd() != session.cwd() {
            self.status.directory = project_label(session.cwd());
            self.menu_key = None;
        }
        self.session = session;
        self.refresh_git_branch();
        self.session_view = None;
        self.stream_text_index = None;
        self.stream_thinking_index = None;
        self.stream_tool_floor = None;
        self.pending_tool_saves.clear();
        self.chat = ChatLog::from_items(items);
        self.reset_tool_expansion_overrides();
        self.chat_layout = crate::ui::ChatLayout::default();
        self.chat_visible_start = 0;
        self.chat_scroll = ChatScroll::default();
        self.clear_selection();
        let totals = self.session.usage_totals();
        self.status.cost_usd = totals.cost_usd.max(0.0);
        self.status.input_tokens = totals.input_tokens;
        self.status.output_tokens = totals.output_tokens;
        self.status.cache_read_tokens = totals.cache_read_tokens;
        self.status.cache_write_tokens = totals.cache_write_tokens;
        self.status.cache_missed_tokens = totals.missed_tokens;
        self.status.cache_missed_cost = totals.missed_cost;
        self.status.cache_hit_rate = self.session.cache_hit_rate();
        self.cache_baseline = self
            .session
            .cache_baseline()
            .map(|(prompt_tokens, reported)| CacheBaseline {
                prompt_tokens,
                reported,
            });
        (self.status.context_used, self.status.context_estimated) = self.session.context_usage();
        self.restore_queued_drafts();
        self.tps.reset();
        self.tps_rendered_at = Instant::now();
        self.status.tokens_per_second = 0.0;
        // Navigation (including /clear and /branch) can change the conversation
        // without changing the session ID. Never deliver old work to the new leaf.
        self.goal = Goal::default();
        self.goal_evaluation = None;
        self.goal_pending_eval = false;
        self.goal_pending_continuation = None;
        self.goal_last_turn_used_tools = false;
        self.aside_runs.clear();
        self.sync_active_modes();
        if switched_tree {
            self.reload_subagents_for_current_session();
        }
        if let Some(level) = thinking {
            self.status.thinking_level = level;
        }
        self.status.state = if self.chat.is_empty() {
            SessionState::New
        } else {
            SessionState::Done
        };
        if let Some((provider, id)) = model {
            let model = providers::models(&self.provider_data_dir)
                .into_iter()
                .find(|model| model.provider == provider && model.id == id);
            match model {
                Some(model) => self.apply_model(model),
                None => {
                    self.status.model = id.clone();
                    self.status.context_limit = 0;
                    self.current_model = Some(ModelChoice {
                        provider,
                        provider_name: String::new(),
                        id,
                        name: String::new(),
                        context_window: None,
                        max_context_window: None,
                        max_tokens: None,
                        input_cost: 0.0,
                        output_cost: 0.0,
                        cache_read_cost: 0.0,
                        cache_write_cost: 0.0,
                        thinking_levels: Vec::new(),
                        default_thinking_level: String::new(),
                        apis: std::collections::BTreeMap::new(),
                        input: Vec::new(),
                    });
                }
            }
        }
        self.chat_scroll.scroll_to_bottom();
    }

    pub fn open_session_picker(&mut self, all: bool) {
        if !self.session.is_persisted() {
            self.push_chat(ChatItem::System {
                name: "session".into(),
                params: "resume".into(),
                body: "Saved sessions are unavailable in --no-session mode.".into(),
                timing: Timing::new(0, 0),
            });
            self.follow_bottom();
            return;
        }
        let cwd = self.session.cwd().to_owned();
        let custom = self.session.custom_session_dir().map(Path::to_owned);
        self.session_view = Some(SessionView::open(
            &cwd,
            custom.as_deref(),
            all,
            &self.provider_data_dir,
        ));
    }

    pub(crate) fn start_new_session(&mut self) {
        let cwd = self.session.cwd().to_owned();
        let custom = self.session.custom_session_dir().map(Path::to_owned);
        let persist = self.session.is_persisted();
        let session = match session::SessionManager::start(
            &cwd,
            custom.as_deref(),
            persist,
            &self.provider_data_dir,
        ) {
            Ok(session) => session,
            Err(error) => {
                self.show_error(format!("Could not create workspace: {error:#}"));
                return;
            }
        };
        self.install_session(session);
        self.status.context_used = 0;
        self.status.state = SessionState::New;
    }

    /// Drop the active session's private workspace when the session was never
    /// saved, so quitting an empty session leaves no directory behind.
    pub fn release_workspace(&self) {
        self.session.release_workspace(&self.provider_data_dir);
    }

    /// Append a model-visible prompt that is hidden from the chat and history.
    fn push_context(&mut self, text: String) {
        if let Err(error) = self.session.append_context(&text) {
            self.chat.push(ChatItem::Error {
                source: "session".into(),
                body: format!("Session save failed: {error:#}"),
                timing: Timing::new(0, 0),
            });
        }
        self.chat.push(ChatItem::Context(text));
    }

    pub(crate) fn push_chat(&mut self, item: ChatItem) {
        if let Err(error) = self.session.append_message(item.clone()) {
            self.chat.push(ChatItem::Error {
                source: "session".into(),
                body: format!("Session save failed: {error:#}"),
                timing: Timing::new(0, 0),
            });
        }
        self.chat.push(item);
    }

    fn select_model(&mut self, model: ModelChoice) {
        let previous_level = self.status.thinking_level.clone();
        self.apply_model(model);
        if self.status.thinking_level != previous_level || self.session.thinking_level().is_none() {
            self.record_thinking_level();
        }
        self.record_model();
    }

    fn record_model(&mut self) {
        if let Some(model) = &self.current_model
            && let Err(error) = self.session.append_model_change(&model.provider, &model.id)
        {
            self.chat.push(ChatItem::Error {
                source: "session".into(),
                body: format!("Could not record model change: {error:#}"),
                timing: Timing::new(0, 0),
            });
        }
    }

    fn deliver_queued(&mut self, kind: QueueKind, item: ChatItem) {
        match kind {
            QueueKind::Steer => {
                self.steer_queue.pop_front();
            }
            QueueKind::FollowUp => {
                self.follow_up_queue.pop_front();
            }
        }
        self.finish_streaming();
        self.push_chat(item);
        self.follow_bottom();
    }

    pub(crate) fn queued_message_count(&self) -> usize {
        self.steer_queue.len() + self.follow_up_queue.len()
    }

    /// Queued messages in display order, with their queue labels.
    pub(crate) fn queued_messages(&self) -> Vec<(&'static str, &str)> {
        self.steer_queue
            .iter()
            .map(|text| ("Steering", text.as_str()))
            .chain(
                self.follow_up_queue
                    .iter()
                    .map(|text| ("Follow-up", text.as_str())),
            )
            .collect()
    }

    fn restore_queued_drafts(&mut self) {
        if self.queued_message_count() == 0 {
            return;
        }
        let mut draft = String::new();
        for text in self
            .steer_queue
            .drain(..)
            .chain(self.follow_up_queue.drain(..))
        {
            if !draft.is_empty() {
                draft.push('\n');
            }
            draft.push_str(&text);
        }
        if self.picker_open() || self.command_menu_draft.is_some() {
            let cursor = if let Some((previous, cursor)) = self.command_menu_draft.take()
                && !previous.is_empty()
            {
                let offset = draft.len() + 1;
                draft.push('\n');
                draft.push_str(&previous);
                offset + cursor
            } else {
                draft.len()
            };
            self.command_menu_draft = Some((draft, cursor));
        } else {
            if !self.editor.is_empty() {
                draft.push('\n');
                draft.push_str(self.editor.text());
            }
            self.editor.set_text(&draft);
            self.reset_prompt_history();
        }
    }

    /// Move the editor contents into one of the mid-run queues.
    fn queue_prompt(&mut self, kind: QueueKind) {
        let text = self.editor.text().trim_end().to_owned();
        if text.trim().is_empty() {
            return;
        }
        let queued = match kind {
            QueueKind::Steer => self.harness.steer(&text),
            QueueKind::FollowUp => self.harness.follow_up(&text),
        };
        if !queued {
            self.push_chat(ChatItem::System {
                name: "queue".into(),
                params: String::new(),
                body: "Could not queue the message. The draft is still in the prompt.".into(),
                timing: Timing::new(0, 0),
            });
            self.chat_scroll.scroll_to_bottom();
            return;
        }
        self.reset_prompt_history();
        self.clear_selection();
        self.editor.clear();
        match kind {
            QueueKind::Steer => self.steer_queue.push_back(text),
            QueueKind::FollowUp => self.follow_up_queue.push_back(text),
        }
    }

    /// Keep the status-bar mode list in sync with the goal lifecycle.
    fn sync_active_modes(&mut self) {
        self.status.active_modes.clear();
        if self.goal.is_active() {
            self.status.active_modes.push("goal".to_owned());
        }
        if self.show_thinking {
            self.status.active_modes.push("vthink".to_owned());
        }
        if self.show_tool_content {
            self.status.active_modes.push("vtools".to_owned());
        }
        let asides = self.aside_runs.len();
        if asides > 0 {
            self.status.active_modes.push(format!("{asides}aside"));
        }
        let processes = self.subagents.processes().running_count();
        if processes > 0 {
            self.status.active_modes.push(format!("{processes}ps"));
        }
        let subagents = self.subagents.running_count();
        if subagents > 0 {
            self.status
                .active_modes
                .push(format!("{subagents}subagent"));
        }
    }

    /// Leave the `eval` status when an evaluation is no longer running.
    fn clear_evaluating_state(&mut self) {
        if self.status.state == SessionState::Evaluating {
            self.status.state = if self.chat.is_empty() {
                SessionState::New
            } else {
                SessionState::Done
            };
        }
    }

    fn goal_idle(&self) -> bool {
        !self.harness.is_running()
            && self.compaction.is_none()
            && self.steer_queue.is_empty()
            && self.follow_up_queue.is_empty()
    }

    pub(crate) fn set_goal(&mut self, objective: &str) {
        let objective = objective.trim();
        if objective.is_empty() {
            self.show_goal_status();
            return;
        }
        self.goal.set(objective);
        self.goal_evaluation = None;
        self.clear_evaluating_state();
        self.goal_pending_eval = false;
        self.goal_pending_continuation = None;
        self.sync_active_modes();
        self.push_chat(ChatItem::System {
            name: "goal".into(),
            params: "set".into(),
            body: format!("Goal set: {objective}"),
            timing: Timing::new(0, 0),
        });
        self.start_goal_work(goal::start_prompt(objective));
    }

    pub(crate) fn pause_goal(&mut self) {
        if !self.goal.pause() {
            self.push_chat(ChatItem::System {
                name: "goal".into(),
                params: "pause".into(),
                body: "No goal set. Use /goal <objective>.".into(),
                timing: Timing::new(0, 0),
            });
            return;
        }
        self.goal_evaluation = None;
        self.clear_evaluating_state();
        self.goal_pending_eval = false;
        self.goal_pending_continuation = None;
        self.sync_active_modes();
        self.push_chat(ChatItem::System {
            name: "goal".into(),
            params: "pause".into(),
            body: "Goal paused.".into(),
            timing: Timing::new(0, 0),
        });
    }

    pub(crate) fn resume_goal(&mut self) {
        if !self.goal.resume() {
            self.push_chat(ChatItem::System {
                name: "goal".into(),
                params: "resume".into(),
                body: "No goal to resume. Use /goal <objective>.".into(),
                timing: Timing::new(0, 0),
            });
            return;
        }
        self.goal_evaluation = None;
        self.clear_evaluating_state();
        self.goal_pending_eval = false;
        self.goal_pending_continuation = None;
        self.sync_active_modes();
        self.push_chat(ChatItem::System {
            name: "goal".into(),
            params: "resume".into(),
            body: format!(
                "Goal resumed: {}",
                self.goal.objective().unwrap_or_default()
            ),
            timing: Timing::new(0, 0),
        });
        let objective = self.goal.objective().unwrap_or_default().to_owned();
        self.start_goal_work(goal::continuation_prompt(
            &objective,
            "the user resumed the goal",
        ));
    }

    pub(crate) fn show_goal_status(&mut self) {
        let mut body = match self.goal.objective() {
            None => "No goal set. Use /goal <objective>.".to_owned(),
            Some(objective) => format!(
                "Objective: {objective}\nStatus: {}\nLoops: {}",
                self.goal.status().label(),
                self.goal.loops()
            ),
        };
        if let Some(reason) = self.goal.last_reason() {
            body.push_str(&format!("\nLast evaluation: {reason}"));
        }
        if self.goal.is_active() && (self.goal_evaluation.is_some() || self.goal_pending_eval) {
            body.push_str("\nEvaluation: in progress");
        }
        self.push_chat(ChatItem::System {
            name: "goal".into(),
            params: "status".into(),
            body,
            timing: Timing::new(0, 0),
        });
    }

    /// Defer the objective until the current turn or compaction finishes.
    fn start_goal_work(&mut self, prompt: String) {
        if !self.goal_idle() {
            self.goal_pending_continuation = Some(prompt);
            return;
        }
        self.dispatch_goal_prompt(prompt);
    }

    fn dispatch_goal_prompt(&mut self, prompt: String) {
        self.push_context(prompt.clone());
        self.dispatch_prompt(&prompt);
    }

    fn dispatch_pending_goal_continuation(&mut self) {
        let Some(prompt) = self.goal_pending_continuation.take() else {
            return;
        };
        if !self.goal.is_active() {
            return;
        }
        if !self.goal_idle() {
            self.goal_pending_continuation = Some(prompt);
            return;
        }
        self.dispatch_goal_prompt(prompt);
    }

    /// Collect the assistant's text for the turn that just finished.
    fn turn_summary(&self) -> String {
        let start = self
            .chat
            .iter()
            .rposition(|item| item.user_text().is_some() || matches!(item, ChatItem::Context(_)))
            .map_or(0, |index| index + 1);
        let mut parts = self
            .chat
            .iter()
            .skip(start)
            .filter_map(|item| match item {
                ChatItem::Assistant(text) if !text.trim().is_empty() => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        if parts.is_empty()
            && let Some(ChatItem::Assistant(text)) =
                self.chat.iter().rev().find(
                    |item| matches!(item, ChatItem::Assistant(text) if !text.trim().is_empty()),
                )
        {
            parts.push(text.clone());
        }
        parts.join("\n\n")
    }

    fn start_goal_evaluation(&mut self) {
        let Some(objective) = self.goal.objective().map(str::to_owned) else {
            self.goal_pending_eval = false;
            return;
        };
        let Some(model) = self.current_model.clone() else {
            self.fail_goal("Cannot evaluate the goal without a selected model.");
            return;
        };
        let summary = self.turn_summary();
        let generation = self.goal.generation();
        let data_dir = self.provider_data_dir.clone();
        let session_id = format!("{}-goal", self.session.id());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let result = goal::evaluate(&data_dir, &model, &session_id, &objective, &summary);
            let cost_usd = result
                .as_ref()
                .map_or(0.0, |evaluation| evaluation.usage.cost_usd(&model));
            let _ = sender.send(GoalRun {
                generation,
                cost_usd,
                result,
            });
        });
        self.goal_evaluation = Some(receiver);
        self.goal_pending_eval = false;
        self.status.state = SessionState::Evaluating;
    }

    fn fail_goal(&mut self, message: &str) {
        self.goal_pending_eval = false;
        self.goal_pending_continuation = None;
        self.goal_evaluation = None;
        self.clear_evaluating_state();
        if self.goal.is_active() {
            self.goal.pause();
        }
        self.sync_active_modes();
        self.push_chat(ChatItem::Error {
            source: "goal".into(),
            body: message.to_owned(),
            timing: Timing::new(0, 0),
        });
    }

    /// Auxiliary requests count toward cost, not main-conversation context or cache usage.
    fn record_auxiliary_cost(&mut self, cost_usd: f64) {
        if cost_usd <= 0.0 {
            return;
        }
        if let Err(error) = self.session.append_usage(SessionUsage {
            cost_usd,
            ..SessionUsage::default()
        }) {
            self.chat.push(ChatItem::Error {
                source: "session".into(),
                body: format!("Could not record usage: {error:#}"),
                timing: Timing::new(0, 0),
            });
        }
        self.status.cost_usd = (self.status.cost_usd + cost_usd).max(0.0);
    }

    fn apply_goal_evaluation(&mut self, run: GoalRun) {
        if run.generation != self.goal.generation() || !self.goal.is_active() {
            return;
        }
        self.record_auxiliary_cost(run.cost_usd);
        // A newer turn may have started *and finished* before this result arrived.
        if self.goal_pending_eval || !self.goal_idle() {
            self.goal_pending_eval = true;
            return;
        }
        let evaluation = match run.result {
            Ok(evaluation) => evaluation,
            Err(error) => {
                self.fail_goal(&format!("Goal evaluation failed: {error:#}"));
                return;
            }
        };
        if evaluation.reached {
            self.goal.complete(&evaluation.reason);
            self.goal_pending_continuation = None;
            self.sync_active_modes();
            self.push_chat(ChatItem::System {
                name: "goal".into(),
                params: "reached".into(),
                body: format!(
                    "Goal reached after {} evaluation(s): {}",
                    self.goal.loops(),
                    evaluation.reason
                ),
                timing: Timing::new(0, 0),
            });
            return;
        }

        let used_tools = self.goal_last_turn_used_tools;
        self.goal.record_loop(&evaluation.reason);
        if !used_tools {
            self.goal.pause();
            self.sync_active_modes();
            self.push_chat(ChatItem::System {
                name: "goal".into(),
                params: "paused".into(),
                body: format!(
                    "Goal not reached ({} evaluation(s)): {}. The last turn made no tool calls, so the loop is paused to avoid spinning. Use /goal resume to continue.",
                    self.goal.loops(),
                    evaluation.reason
                ),
                timing: Timing::new(0, 0),
            });
            return;
        }
        let objective = self.goal.objective().unwrap_or_default().to_owned();
        self.goal_pending_continuation =
            Some(goal::continuation_prompt(&objective, &evaluation.reason));
        self.push_chat(ChatItem::System {
            name: "goal".into(),
            params: "continue".into(),
            body: format!(
                "Goal not reached ({} evaluation(s)): {}. Continuing.",
                self.goal.loops(),
                evaluation.reason
            ),
            timing: Timing::new(0, 0),
        });
    }

    /// Advance the goal loop: apply a finished evaluation, dispatch a pending
    /// continuation when idle, then start the next evaluation.
    pub fn poll_goal(&mut self) {
        if let Some(receiver) = self.goal_evaluation.as_ref() {
            match receiver.try_recv() {
                Ok(run) => {
                    self.goal_evaluation = None;
                    self.apply_goal_evaluation(run);
                    self.clear_evaluating_state();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.goal_evaluation = None;
                    self.fail_goal("Goal evaluator stopped unexpectedly.");
                }
            }
        }
        self.dispatch_pending_goal_continuation();
        if self.goal_pending_eval
            && self.goal.is_active()
            && self.goal_evaluation.is_none()
            && self.goal_idle()
        {
            self.start_goal_evaluation();
        }
    }

    // A failed or empty turn has no summary to evaluate. Do not leave an
    // apparently active goal idle, or accept a verdict from a previous turn.
    fn finish_goal_turn(&mut self, items: &[ChatItem]) {
        if !self.goal.is_active() || self.goal_pending_continuation.is_some() {
            return;
        }
        if items
            .iter()
            .any(|item| matches!(item, ChatItem::Error { .. }))
        {
            self.pause_interrupted_goal("the model request failed");
        } else if items
            .iter()
            .any(|item| matches!(item, ChatItem::Assistant(text) if !text.trim().is_empty()))
        {
            self.goal_pending_eval = true;
        } else {
            self.pause_interrupted_goal("the model returned no answer");
        }
    }

    fn pause_interrupted_goal(&mut self, reason: &str) {
        if !self.goal.is_active() {
            return;
        }
        self.goal.pause();
        self.goal_evaluation = None;
        self.goal_pending_eval = false;
        self.goal_pending_continuation = None;
        self.sync_active_modes();
        self.push_chat(ChatItem::System {
            name: "goal".into(),
            params: "paused".into(),
            body: format!("Goal paused because {reason}. Use /goal resume to continue."),
            timing: Timing::new(0, 0),
        });
    }

    /// Pull the most recently queued message back into the prompt editor,
    /// above whatever is already typed.
    fn pop_queued_to_editor(&mut self) {
        let Some((kind, text)) = self.harness.unqueue_last() else {
            return;
        };
        let queue = match kind {
            QueueKind::Steer => &mut self.steer_queue,
            QueueKind::FollowUp => &mut self.follow_up_queue,
        };
        if let Some(index) = queue.iter().rposition(|item| item == &text) {
            queue.remove(index);
        }

        if self.picker_open() || self.command_menu_draft.is_some() {
            self.close_menu();
            self.restore_command_draft();
        }
        let existing = self.editor.text().to_owned();
        let cursor = text.len();
        let combined = if existing.is_empty() {
            text
        } else {
            format!("{text}\n{existing}")
        };
        self.reset_prompt_history();
        self.clear_selection();
        self.editor.set_text(&combined);
        self.editor.set_cursor(cursor.min(combined.len()));
        self.menu = None;
        self.menu_key = None;
        self.sync_menu();
    }

    /// Ask a side question with a snapshot of the current context. The answer
    /// is displayed but never added to the model-visible conversation.
    pub(crate) fn start_aside(&mut self, question: &str) {
        let question = question.trim();
        if question.is_empty() {
            self.push_chat(ChatItem::System {
                name: "aside".into(),
                params: "usage".into(),
                body: "Usage: /aside <question>".into(),
                timing: Timing::new(0, 0),
            });
            return;
        }
        let Some(model) = self.current_model.clone() else {
            self.push_chat(ChatItem::Error {
                source: "aside".into(),
                body: "Select a model before asking an aside.".into(),
                timing: Timing::new(0, 0),
            });
            return;
        };
        let history = self.chat.to_vec();
        let cwd = self.session.cwd().to_owned();
        let data_dir = self.provider_data_dir.clone();
        let system_prompt = self
            .session
            .compaction_system_prompt()
            .unwrap_or_else(|| crate::system_prompt::build(&cwd, &data_dir));
        let thinking_level = self.status.thinking_level.clone();
        let session_id = self.session.id().to_owned();
        let question = question.to_owned();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let outcome = aside::ask(
                &data_dir,
                &model,
                &session_id,
                &system_prompt,
                &thinking_level,
                &history,
                &question,
            );
            let cost_usd = outcome
                .as_ref()
                .map(|answer| answer.usage.cost_usd(&model))
                .unwrap_or_default();
            let _ = sender.send(AsideResult {
                question,
                elapsed: started.elapsed(),
                cost_usd,
                outcome,
            });
        });
        self.aside_runs.push(receiver);
        self.sync_active_modes();
    }

    /// Collect finished asides and update the in-flight mode count.
    pub fn poll_asides(&mut self) {
        let mut index = 0;
        while index < self.aside_runs.len() {
            match self.aside_runs[index].try_recv() {
                Ok(result) => {
                    self.aside_runs.remove(index);
                    self.apply_aside(result);
                    self.sync_active_modes();
                }
                Err(TryRecvError::Empty) => index += 1,
                Err(TryRecvError::Disconnected) => {
                    self.aside_runs.remove(index);
                    self.push_chat(ChatItem::Error {
                        source: "aside".into(),
                        body: "Aside request ended unexpectedly.".into(),
                        timing: Timing::new(0, 0),
                    });
                    self.sync_active_modes();
                }
            }
        }
    }

    /// Poll background subagents for mode/cost changes and deliver queued
    /// mailbox updates when the main agent is idle.
    pub fn poll_subagents(&mut self) {
        let tps_events = self.subagents.take_tps_events();
        if !tps_events.is_empty() {
            for (at, tokens) in tps_events {
                self.tps.record_tokens(tokens, at);
            }
            let now = Instant::now();
            self.refresh_tps(now, self.status.tokens_per_second == 0.0);
        }
        let running = self.subagents.running_count();
        if running != self.subagent_running_count {
            self.subagent_running_count = running;
            self.sync_active_modes();
        }
        let total = self.subagents.total_cost_usd();
        if total > self.subagent_cost_accounted {
            let delta = total - self.subagent_cost_accounted;
            self.subagent_cost_accounted = total;
            if delta > 0.0 {
                match self.session.append_usage(SessionUsage {
                    cost_usd: delta,
                    ..SessionUsage::default()
                }) {
                    Ok(()) => {
                        self.status.cost_usd = (self.status.cost_usd + delta).max(0.0);
                        self.subagents.mark_cost_accounted(total);
                    }
                    Err(error) => {
                        self.chat.push(ChatItem::Error {
                            source: "subagents".into(),
                            body: format!("Could not record subagent cost: {error:#}"),
                            timing: Timing::new(0, 0),
                        });
                    }
                }
            }
        }
        if self.subagent_wake_suppressed
            || self.harness.is_running()
            || self.compaction.is_some()
            || self.goal_evaluation.is_some()
            || self.goal_pending_eval
            || self.goal_pending_continuation.is_some()
            || !self.steer_queue.is_empty()
            || !self.follow_up_queue.is_empty()
        {
            return;
        }
        let delivered = self.subagents.take_delivered(crate::subagents::ROOT);
        if delivered.is_empty() {
            return;
        }
        for update in &delivered {
            self.push_context(update.context.clone());
            self.push_chat(update.notice.clone());
        }
        if self.current_model.is_some() {
            let prompt = delivered
                .last()
                .map(|update| update.context.clone())
                .unwrap_or_default();
            self.dispatch_prompt(&prompt);
        }
    }

    /// Poll background shell processes for mode changes and completion notices.
    pub fn poll_processes(&mut self) {
        let processes = self.subagents.processes();
        for notice in processes.take_notices() {
            self.push_chat(ChatItem::ToolCall {
                id: String::new(),
                name: crate::processes::BACKGROUND_TOOL.into(),
                arguments: notice.params,
                result: notice.body,
                images: Vec::new(),
                is_error: false,
                timing: Timing::new(0, 0),
            });
        }
        let running = processes.running_count();
        if running != self.process_running_count {
            self.process_running_count = running;
            self.sync_active_modes();
        }
    }

    pub(crate) fn show_processes_status(&mut self) {
        let running_processes = self.subagents.processes().running_count();
        let running_bash = self.subagents.running_bash_count();
        let running_subagents = self.subagents.running_count();
        let body = self.subagents.process_status_text();
        self.push_chat(ChatItem::System {
            name: "process list".into(),
            params: format!("${running_bash} &{running_processes} >{running_subagents}"),
            body,
            timing: Timing::new(0, 0),
        });
        self.follow_bottom();
    }

    fn apply_aside(&mut self, result: AsideResult) {
        self.record_auxiliary_cost(result.cost_usd);
        let elapsed_ms = result.elapsed.as_millis() as u64;
        match result.outcome {
            Ok(answer) => {
                self.push_chat(ChatItem::System {
                    name: "aside".into(),
                    params: result.question,
                    body: answer.text.trim_end().to_owned(),
                    timing: Timing::new(elapsed_ms, elapsed_ms),
                });
                // The first delivery is expanded so the answer is immediately
                // visible; later the aside follows the normal collapsed rules.
                let index = self.chat.len().saturating_sub(1);
                self.tool_expansion_overrides.insert(index, true);
                self.tool_expansion_revision = self.tool_expansion_revision.wrapping_add(1);
            }
            Err(error) => {
                self.push_chat(ChatItem::Error {
                    source: "aside".into(),
                    body: format!("{error:#}"),
                    timing: Timing::new(elapsed_ms, elapsed_ms),
                });
            }
        }
        self.follow_bottom();
    }

    /// Refresh the displayed rate at the meter's render cadence, or force an
    /// update after the provider reports final usage.
    fn refresh_tps(&mut self, now: Instant, force: bool) {
        let interval = if self.tps.has_events() {
            tps::RENDER_INTERVAL
        } else {
            tps::IDLE_INTERVAL
        };
        if !force && now.saturating_duration_since(self.tps_rendered_at) < interval {
            return;
        }
        self.tps_rendered_at = now;
        self.status.tokens_per_second = self.tps.rate(now);
    }

    fn apply_metrics(&mut self, metrics: RunMetrics) {
        let now = Instant::now();
        // Streaming usage already corrected each round; only harnesses that
        // never reported usage need the run total applied here.
        if self.tps.reported_since_start() {
            self.tps.start_message();
        } else {
            self.tps.finish_message(metrics.output_tokens, now);
        }
        self.refresh_tps(now, true);
        if metrics.context_tokens == 0 {
            return;
        }
        self.status.context_used = metrics.context_tokens;
        self.status.context_estimated = metrics.context_estimated;
        self.status.cost_usd = (self.status.cost_usd + metrics.cost_usd).max(0.0);
        self.status.input_tokens = self
            .status
            .input_tokens
            .saturating_add(metrics.input_tokens);
        self.status.output_tokens = self
            .status
            .output_tokens
            .saturating_add(metrics.output_tokens);
        self.status.cache_read_tokens = self
            .status
            .cache_read_tokens
            .saturating_add(metrics.cache_read_tokens);
        self.status.cache_write_tokens = self
            .status
            .cache_write_tokens
            .saturating_add(metrics.cache_write_tokens);
        if let Some(context) = self
            .current_model
            .as_ref()
            .and_then(|model| model.active_context_window())
        {
            self.status.context_limit = context;
        }

        // Cache accounting uses the final request, not the run total across
        // tool rounds, so earlier rounds do not inflate the baseline.
        let prompt_tokens = metrics.context_prompt_tokens;
        let cache_read_last = metrics.context_cache_read_tokens;
        let cache_write_last = metrics.context_cache_write_tokens;
        self.status.cache_hit_rate =
            (prompt_tokens > 0).then(|| cache_read_last as f64 / prompt_tokens as f64 * 100.0);

        let mut missed_tokens = 0;
        let mut missed_cost = 0.0;
        if prompt_tokens > 0
            && let Some(previous) = self.cache_baseline
            && (cache_read_last > 0 || cache_write_last > 0 || previous.reported)
        {
            let missed = previous
                .prompt_tokens
                .min(prompt_tokens)
                .saturating_sub(cache_read_last);
            if missed > 1024 {
                missed_tokens = missed;
                if let Some(model) = &self.current_model {
                    missed_cost = missed as f64
                        * (model.input_cost - model.cache_read_cost).max(0.0)
                        / 1_000_000.0;
                }
                self.status.cache_missed_tokens = self
                    .status
                    .cache_missed_tokens
                    .saturating_add(missed_tokens);
                self.status.cache_missed_cost += missed_cost;
            }
        }
        self.cache_baseline = (prompt_tokens > 0).then_some(CacheBaseline {
            prompt_tokens,
            reported: cache_read_last > 0
                || cache_write_last > 0
                || self
                    .cache_baseline
                    .is_some_and(|baseline| baseline.reported),
        });

        let usage = SessionUsage {
            input_tokens: metrics.input_tokens,
            output_tokens: metrics.output_tokens,
            cache_read_tokens: metrics.cache_read_tokens,
            cache_write_tokens: metrics.cache_write_tokens,
            context_tokens: metrics.context_tokens,
            context_estimated: metrics.context_estimated,
            context_prompt_tokens: prompt_tokens,
            context_cache_read_tokens: cache_read_last,
            context_cache_write_tokens: cache_write_last,
            cost_usd: metrics.cost_usd,
            missed_tokens,
            missed_cost,
        };
        if let Err(error) = self.session.append_usage(usage) {
            self.chat.push(ChatItem::Error {
                source: "session".into(),
                body: format!("Could not record usage: {error:#}"),
                timing: Timing::new(0, 0),
            });
        }
        if missed_tokens > 1024 {
            self.push_chat(ChatItem::System {
                name: "cache".into(),
                params: format!(
                    "miss | {} prompt tokens re-billed (~${missed_cost:.3})",
                    crate::harness::format_context_size(missed_tokens)
                ),
                body: String::new(),
                timing: Timing::new(0, 0),
            });
        }
    }

    fn record_thinking_level(&mut self) {
        let level = self.status.thinking_level.clone();
        if let Err(error) = self.session.append_thinking_level_change(&level) {
            self.chat.push(ChatItem::Error {
                source: "session".into(),
                body: format!("Could not record thinking level: {error:#}"),
                timing: Timing::new(0, 0),
            });
        }
    }

    pub fn current_model(&self) -> Option<&ModelChoice> {
        self.current_model.as_ref()
    }

    /// Apply the configured default model, resolving its display name from the
    /// cached provider catalog when available.
    pub fn set_configured_model(&mut self, provider: &str, id: &str) {
        self.default_model = Some((provider.to_owned(), id.to_owned()));
        if let Some(model) = providers::models(&self.provider_data_dir)
            .into_iter()
            .find(|model| model.provider == provider && model.id == id)
        {
            self.apply_model(model);
        } else {
            self.status.model = id.to_owned();
        }
    }

    fn apply_model(&mut self, model: ModelChoice) {
        self.status.model = if model.name.is_empty() {
            model.id.clone()
        } else {
            model.name.clone()
        };
        self.status.context_limit = model.active_context_window().unwrap_or_default();
        let levels = thinking_levels(&model);
        if !levels
            .iter()
            .any(|level| level == &self.status.thinking_level)
        {
            let preferred = if levels
                .iter()
                .any(|level| level == &model.default_thinking_level)
            {
                model.default_thinking_level.clone()
            } else if levels.iter().any(|level| level == "medium") {
                "medium".to_owned()
            } else if levels.iter().any(|level| level == "high") {
                "high".to_owned()
            } else {
                levels[0].clone()
            };
            self.status.thinking_level = preferred;
        }
        self.current_model = Some(model);
    }

    fn cycle_thinking_level(&mut self) {
        let levels = self
            .current_model
            .as_ref()
            .map(thinking_levels)
            .unwrap_or_else(|| {
                providers::DEFAULT_THINKING_LEVELS
                    .iter()
                    .map(|level| (*level).to_owned())
                    .collect()
            });
        if levels.is_empty() {
            return;
        }
        let current = levels
            .iter()
            .position(|level| level == &self.status.thinking_level)
            .unwrap_or(levels.len() - 1);
        let next = levels[(current + 1) % levels.len()].clone();
        if next != self.status.thinking_level {
            self.status.thinking_level = next;
            self.record_thinking_level();
        }
    }

    fn default_model_reference(&self) -> Option<(&str, &str)> {
        self.default_model
            .as_ref()
            .map(|(provider, id)| (provider.as_str(), id.as_str()))
    }

    fn save_default_model(&mut self) {
        let Some(MenuAction::Model {
            provider,
            provider_name,
            id,
            name,
            context_window,
            max_context_window,
        }) = self
            .menu
            .as_ref()
            .and_then(Menu::selected_item)
            .map(|item| item.action.clone())
        else {
            return;
        };

        if let Err(error) = providers::set_default_model(&self.provider_data_dir, &provider, &id) {
            self.push_chat(ChatItem::Error {
                source: "models".into(),
                body: format!("Could not save default model: {error:#}"),
                timing: Timing::new(0, 0),
            });
            self.follow_bottom();
            self.clear_selection();
            return;
        }

        let model = self
            .model_choices
            .iter()
            .find(|model| model.provider == provider && model.id == id)
            .cloned()
            .unwrap_or_else(|| ModelChoice {
                provider: provider.clone(),
                provider_name: provider_name.clone(),
                id: id.clone(),
                name: name.clone(),
                context_window,
                max_context_window,
                max_tokens: None,
                input_cost: 0.0,
                output_cost: 0.0,
                cache_read_cost: 0.0,
                cache_write_cost: 0.0,
                thinking_levels: Vec::new(),
                default_thinking_level: String::new(),
                apis: std::collections::BTreeMap::new(),
                input: Vec::new(),
            });
        self.default_model = Some((provider, id.clone()));
        self.select_model(model);
        self.close_menu();
        self.push_chat(ChatItem::System {
            name: "models".into(),
            params: id.clone(),
            body: format!("Default model set to {name} ({provider_name}/{id})."),
            timing: Timing::new(0, 0),
        });
        self.follow_bottom();
        self.clear_selection();
    }

    pub(crate) fn sync_menu(&mut self) {
        let text = self.editor.text();
        let cursor = self.editor.cursor();
        if self
            .menu_key
            .as_ref()
            .is_some_and(|(previous, offset)| previous == text && *offset == cursor)
        {
            return;
        }
        let key = (text.to_owned(), cursor);
        if let Some(fill) = &self.placeholder_fill {
            if placeholder_matches(text, cursor, fill.command) {
                self.menu = Some(Menu::placeholder_argument(
                    fill.command,
                    &fill.value,
                    &fill.description,
                ));
                self.menu_key = Some(key);
                return;
            }
            self.placeholder_fill = None;
        }
        self.menu = if self.command_menu {
            Menu::commands(text)
        } else if self.model_picker_open {
            Menu::models_with_visibility(
                &self.model_choices,
                models_query(text, cursor).unwrap_or(&text[..cursor]),
                self.default_model_reference(),
                &self.model_visibility,
                self.show_hidden_models,
            )
        } else if text.starts_with('/') {
            // Typing a slash command opens command completions; once the
            // command is followed by a space, show its argument tree.
            Menu::slash(text, cursor)
        } else {
            Menu::build(text, cursor, self.session.cwd())
        };
        self.menu_key = Some(key);
    }

    fn close_menu(&mut self) {
        self.placeholder_fill = None;
        let closing_model_picker = std::mem::take(&mut self.model_picker_open);
        if closing_model_picker {
            self.model_choices.clear();
        }
        if closing_model_picker || self.command_menu {
            self.editor.clear();
        }
        self.menu = None;
        self.command_menu = false;
        self.menu_key = Some((self.editor.text().to_owned(), self.editor.cursor()));
        if closing_model_picker {
            self.restore_command_draft();
        }
    }

    fn restore_command_draft(&mut self) {
        if let Some((text, cursor)) = self.command_menu_draft.take() {
            self.editor.set_text(&text);
            self.editor.set_cursor(cursor);
            self.menu_key = None;
        }
    }

    fn toggle_command_menu(&mut self) {
        if self.picker_open() || self.command_menu_draft.is_some() {
            self.close_menu();
            self.restore_command_draft();
        } else {
            // Even an empty draft keeps command mode active after Tab.
            let cursor = self.editor.cursor();
            self.command_menu_draft = Some((self.editor.take(), cursor));
            self.command_menu = true;
            self.menu_key = None;
            self.sync_menu();
        }
    }

    pub(crate) fn picker_open(&self) -> bool {
        self.command_menu || self.model_picker_open
    }

    pub(crate) fn modal_open(&self) -> bool {
        self.tree_view.is_some()
            || self.provider_view.is_some()
            || self.mcp_view.is_some()
            || self.session_view.is_some()
            || self.branch_view.is_some()
    }

    pub fn handle_event(&mut self, event: Event) {
        self.sync_menu();
        let modal = self.modal_open();
        match event {
            Event::Mouse(mouse) if modal => self.scroll_modal(mouse),
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                if is_typing_key(&key) {
                    self.cursor_blink = true;
                    self.cursor_blink_reset = true;
                }
                self.handle_key(key);
            }
            Event::Paste(text) if modal => {
                if !text.is_empty() {
                    self.cursor_blink = true;
                    self.cursor_blink_reset = true;
                }
                // Only the focused, single-line field may receive a paste. In
                // particular, never paste credentials into the underlying prompt.
                let text = text.lines().collect::<Vec<_>>().join(" ");
                let text = text.replace('\t', " ").replace(char::is_control, "");
                if let Some(edit) = self
                    .mcp_view
                    .as_mut()
                    .and_then(|view| view.tool_edit.as_mut())
                {
                    if edit.field == 0 {
                        edit.name.push_str(&text);
                    } else if edit.field == 1 {
                        edit.description.push_str(&text);
                    } else {
                        return;
                    }
                    edit.error = None;
                } else if let Some(form) = self.mcp_view.as_mut().and_then(|view| view.add.as_mut())
                {
                    form.push_text(&text);
                } else if let Some(input) = self
                    .mcp_view
                    .as_mut()
                    .and_then(|view| view.login.as_mut())
                    .and_then(|login| login.input.as_mut())
                    .or_else(|| {
                        self.provider_view
                            .as_mut()
                            .and_then(|view| view.input.as_mut())
                    })
                    .or_else(|| {
                        self.session_view
                            .as_mut()
                            .and_then(|view| view.input.as_mut())
                    })
                {
                    input.push_str(&text);
                }
            }
            Event::Paste(text) => {
                if !text.is_empty() {
                    self.cursor_blink = true;
                    self.cursor_blink_reset = true;
                }
                self.reset_prompt_history();
                self.editor.insert_str(&text);
            }
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Resize(_, _) => self.clear_selection(),
            Event::FocusGained => self.focused = true,
            Event::FocusLost => self.focused = false,
            _ => {}
        }
        // Keep the visible completion state in sync in the same event, rather
        // than waiting for the next draw to apply a typed filter.
        self.sync_menu();
    }

    fn handle_key(&mut self, key: KeyEvent) {
        let key = navigation_key(key);
        if self.mcp_view.is_some() {
            self.handle_mcp_key(key);
            return;
        }
        if self.tree_view.is_some() {
            self.handle_tree_key(key);
            return;
        }
        if self.provider_view.is_some() {
            self.handle_provider_key(key);
            return;
        }
        if self.branch_view.is_some() {
            self.handle_branch_key(key);
            return;
        }
        if self.session_view.is_some() {
            self.handle_session_key(key);
            return;
        }
        let command_active = self.picker_open() || self.command_menu_draft.is_some();
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('g')) {
            if self.menu.is_some() || command_active {
                self.close_menu();
                self.restore_command_draft();
            } else if key.code == KeyCode::Esc {
                self.open_tree();
            }
            return;
        }
        if control && key.code == KeyCode::Char('c') {
            if command_active {
                self.close_menu();
                self.restore_command_draft();
            } else {
                self.cancel();
            }
            return;
        }
        if key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.subagents.processes().request_detach();
            return;
        }
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::ALT) {
            self.toggle_command_menu();
            return;
        }
        if key.code == KeyCode::Char('h')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.model_picker_open
        {
            self.toggle_selected_model_visibility();
            return;
        }
        if key.code == KeyCode::Char('h')
            && key.modifiers.contains(KeyModifiers::ALT)
            && self.model_picker_open
        {
            self.show_hidden_models = !self.show_hidden_models;
            self.rebuild_menu_preserving_selection();
            return;
        }
        if key.code == KeyCode::Char('s')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self
                .menu
                .as_ref()
                .is_some_and(|menu| menu.kind == MenuKind::Models)
        {
            self.save_default_model();
            return;
        }

        match key.code {
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.pending_actions
                    .push_back(AppAction::OpenExternalEditor);
            }
            KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.paste_clipboard();
            }
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.show_thinking = !self.show_thinking;
                self.sync_active_modes();
                self.chat_scroll.preserve_bottom_on_next_layout();
                self.clear_selection();
            }
            KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.show_tool_content = !self.show_tool_content;
                self.sync_active_modes();
                self.reset_tool_expansion_overrides();
                self.chat_scroll.preserve_bottom_on_next_layout();
                self.clear_selection();
            }
            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.selected_text.is_some() {
                    self.pending_actions.push_back(AppAction::CopySelection);
                }
            }
            KeyCode::BackTab | KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.cycle_thinking_level();
            }
            KeyCode::Tab if self.menu.is_some() => self.complete_menu(),
            KeyCode::PageUp if self.menu.is_some() => self.select_menu_page(false),
            KeyCode::PageDown if self.menu.is_some() => self.select_menu_page(true),
            KeyCode::PageUp => {
                self.scroll_chat_up(self.chat_scroll.viewport_height().max(1));
            }
            KeyCode::PageDown => {
                self.scroll_chat_down(self.chat_scroll.viewport_height().max(1));
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::ALT) => {
                self.pop_queued_to_editor();
            }
            KeyCode::Up if self.menu_takes_arrows() => self.select_menu(false),
            KeyCode::Down if self.menu_takes_arrows() => self.select_menu(true),
            KeyCode::Home if self.menu.is_some() => self.select_menu_first(),
            KeyCode::End if self.menu.is_some() => self.select_menu_last(),
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.reset_prompt_history();
                self.editor.newline();
            }
            KeyCode::Enter
                if self.menu.is_some() || self.model_picker_open || self.command_menu =>
            {
                self.accept_menu();
            }
            KeyCode::Enter if self.command_menu_draft.is_some() => {
                if slash_invocation(self.editor.text()).is_some() {
                    self.submit();
                }
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                self.follow_up_submit();
            }
            KeyCode::Enter => self.submit(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.reset_prompt_history();
                self.editor.clear();
            }
            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.reset_prompt_history();
                self.editor.delete_current_line();
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.move_home();
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.move_end();
            }
            KeyCode::Left
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.editor.move_word_left();
            }
            KeyCode::Right
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.editor.move_word_right();
            }
            KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
                self.reset_prompt_history();
                self.editor.backspace_word();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.reset_prompt_history();
                self.editor.insert(character);
            }
            KeyCode::Backspace => {
                self.reset_prompt_history();
                self.editor.backspace();
            }
            KeyCode::Delete => {
                self.reset_prompt_history();
                self.editor.delete();
            }
            KeyCode::Left => self.editor.move_left(),
            KeyCode::Right => self.editor.move_right(),
            KeyCode::Up
                if !command_active
                    && self.at_first_prompt_line()
                    && self.move_prompt_history(false) => {}
            KeyCode::Down
                if !command_active
                    && self.at_last_prompt_line()
                    && self.move_prompt_history(true) => {}
            KeyCode::Up => self.editor.move_up(),
            KeyCode::Down => self.editor.move_down(),
            KeyCode::Home => self.scroll_chat_home(),
            KeyCode::End => self.scroll_chat_end(),
            _ => {}
        }
    }

    fn paste_clipboard(&mut self) {
        let Some(paste) = crate::images::read_clipboard_paste() else {
            return;
        };
        let text = match paste {
            crate::images::ClipboardPaste::Text(text) => text,
            crate::images::ClipboardPaste::Image { bytes, mime_type } => {
                match crate::images::save_clipboard_image(&bytes, &mime_type) {
                    Ok(path) => shell_words::quote(&path.to_string_lossy()).into_owned(),
                    Err(error) => {
                        self.push_chat(ChatItem::Error {
                            source: "clipboard".into(),
                            body: format!("Could not save pasted image: {error}"),
                            timing: Timing::new(0, 0),
                        });
                        return;
                    }
                }
            }
        };
        let cursor = self.editor.cursor();
        let before = self.editor.text()[..cursor].chars().next_back();
        let after = self.editor.text()[cursor..].chars().next();
        let mut insertion = String::new();
        if before.is_some_and(|character| !character.is_whitespace()) {
            insertion.push(' ');
        }
        insertion.push_str(&text);
        if after.is_some_and(|character| !character.is_whitespace()) {
            insertion.push(' ');
        }
        self.reset_prompt_history();
        self.editor.insert_str(&insertion);
    }

    pub(crate) fn apply_external_edit(&mut self, text: &str) {
        self.reset_prompt_history();
        self.editor.set_text(text);
    }

    fn reset_prompt_history(&mut self) {
        self.prompt_history_index = None;
        self.prompt_history_draft = None;
    }

    /// Keep a command invocation in the prompt history so Up recalls it like a
    /// submitted prompt. The item is displayless and never reaches the model.
    fn remember_command(&mut self, full_text: &str) {
        self.push_chat(ChatItem::Command(full_text.to_owned()));
    }

    fn prompt_history(&self) -> Vec<String> {
        self.chat
            .iter()
            .filter_map(|item| match item {
                ChatItem::User(prompt)
                | ChatItem::UserWithImages { text: prompt, .. }
                | ChatItem::Command(prompt) => Some(prompt.clone()),
                _ => None,
            })
            .collect()
    }

    fn at_first_prompt_line(&self) -> bool {
        !self.editor.text()[..self.editor.cursor()].contains('\n')
    }

    fn at_last_prompt_line(&self) -> bool {
        !self.editor.text()[self.editor.cursor()..].contains('\n')
    }

    fn move_prompt_history(&mut self, forward: bool) -> bool {
        let history = self.prompt_history();
        if forward {
            let Some(index) = self.prompt_history_index else {
                return false;
            };
            if index + 1 < history.len() {
                let next = index + 1;
                self.prompt_history_index = Some(next);
                self.editor.set_text(&history[next]);
            } else {
                self.prompt_history_index = None;
                self.editor = self.prompt_history_draft.take().unwrap_or_default();
            }
        } else if history.is_empty() {
            return false;
        } else {
            let next = self
                .prompt_history_index
                .map_or(history.len() - 1, |index| index.saturating_sub(1));
            if self.prompt_history_index.is_none() {
                self.prompt_history_draft = Some(self.editor.clone());
            }
            self.prompt_history_index = Some(next);
            self.editor.set_text(&history[next]);
        }
        self.suppress_menu_after_recall();
        true
    }

    /// Recalled text was not typed now, so keep completions closed over it.
    /// Up and Down keep cycling history until the recalled text is edited.
    fn suppress_menu_after_recall(&mut self) {
        self.menu = None;
        self.menu_key = Some((self.editor.text().to_owned(), self.editor.cursor()));
    }

    /// Follow new output only when the view is already at the bottom.
    fn follow_bottom(&mut self) {
        if self.chat_scroll.offset() == 0 {
            self.chat_scroll.scroll_to_bottom();
        }
    }

    fn scroll_chat_home(&mut self) {
        self.chat_scroll.scroll_to(0);
        self.chat_visible_start = 0;
    }

    fn scroll_chat_end(&mut self) {
        self.chat_scroll.scroll_to_bottom();
        self.chat_visible_start = self.chat_scroll.top();
    }

    pub(crate) fn tool_content_expanded(&self, index: usize) -> bool {
        self.tool_expansion_overrides
            .get(&index)
            .copied()
            .unwrap_or(self.show_tool_content)
    }

    pub(crate) fn tool_expansion_revision(&self) -> u64 {
        self.tool_expansion_revision
    }

    fn toggle_tool_expansion(&mut self, index: usize) {
        if !self.chat.get(index).is_some_and(ChatItem::is_collapsible) {
            return;
        }
        let expanded = !self.tool_content_expanded(index);
        self.tool_expansion_overrides.insert(index, expanded);
        self.tool_expansion_revision = self.tool_expansion_revision.wrapping_add(1);
        self.chat_scroll.preserve_bottom_on_next_layout();
        self.clear_selection();
    }

    fn reset_tool_expansion_overrides(&mut self) {
        self.tool_expansion_overrides.clear();
        self.tool_expansion_revision = self.tool_expansion_revision.wrapping_add(1);
        self.tool_click_candidate = None;
    }

    fn clear_selection(&mut self) {
        self.chat_selection = None;
        self.selected_text = None;
    }

    /// Mouse wheel input moves the cursor in modal lists instead of scrolling
    /// the chat underneath them.
    fn scroll_modal(&mut self, mouse: MouseEvent) {
        let forward = match mouse.kind {
            MouseEventKind::ScrollUp => false,
            MouseEventKind::ScrollDown => true,
            _ => return,
        };
        for _ in 0..MOUSE_SCROLL_LINES {
            if let Some(view) = &mut self.mcp_view {
                if view.add.is_some() || view.login.is_some() || view.tool_edit.is_some() {
                    return;
                }
                if view.tool_selection.is_some() {
                    view.move_tool_selection(forward, 1);
                } else if view.detail {
                    if forward {
                        view.scroll = view.scroll.saturating_add(1);
                    } else {
                        view.scroll = view.scroll.saturating_sub(1);
                    }
                } else {
                    view.select(forward);
                }
            } else if let Some(view) = &mut self.tree_view {
                view.move_selection(forward);
            } else if let Some(view) = &mut self.provider_view {
                if view.input.is_none() {
                    view.select(forward);
                }
            } else if let Some(view) = &mut self.session_view {
                if view.input.is_none() && view.pending_delete.is_none() {
                    view.select(forward);
                }
            } else if let Some(view) = &mut self.branch_view {
                view.select(forward);
            }
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_chat_up(MOUSE_SCROLL_LINES),
            MouseEventKind::ScrollDown => self.scroll_chat_down(MOUSE_SCROLL_LINES),
            MouseEventKind::Down(MouseButton::Left) => {
                if mouse.modifiers.contains(KeyModifiers::CONTROL)
                    && let Some(url) = self.link_at_mouse(mouse)
                {
                    self.clear_selection();
                    self.pending_actions.push_back(AppAction::OpenUrl(url));
                    return;
                }
                self.selected_text = None;
                let position = self
                    .chat_contains(mouse.column, mouse.row)
                    .then(|| self.position_from_mouse(mouse.column, mouse.row))
                    .flatten();
                self.tool_click_candidate =
                    position.and_then(|position| crate::ui::tool_index_at_row(self, position.row));
                self.chat_selection = position.map(ChatSelection::new);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(position) = self.position_from_mouse(mouse.column, mouse.row)
                    && let Some(selection) = &mut self.chat_selection
                {
                    selection.update_focus(position);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(selection) = &mut self.chat_selection {
                    selection.finish();
                }
                let empty_click = self
                    .chat_selection
                    .as_ref()
                    .is_none_or(ChatSelection::is_empty);
                if empty_click {
                    self.chat_selection = None;
                    if let Some(index) = self.tool_click_candidate.take()
                        && self.chat_contains(mouse.column, mouse.row)
                    {
                        self.toggle_tool_expansion(index);
                    }
                } else {
                    self.tool_click_candidate = None;
                }
            }
            _ => {}
        }
    }

    /// Returns the openable link under the pointer, if any.
    fn link_at_mouse(&self, mouse: MouseEvent) -> Option<String> {
        if !self.chat_contains(mouse.column, mouse.row) {
            return None;
        }
        let position = self.position_from_mouse(mouse.column, mouse.row)?;
        crate::ui::link_at(self, position).filter(|url| crate::open::is_openable(url))
    }

    fn chat_contains(&self, column: u16, row: u16) -> bool {
        let area = self.chat_area;
        column >= area.x
            && column < area.x + area.width
            && row >= area.y
            && row < area.y + area.height
    }

    fn position_from_mouse(&self, column: u16, row: u16) -> Option<ChatPosition> {
        let area = self.chat_area;
        if area.is_empty() {
            return None;
        }
        let right = area.x + area.width;
        let bottom = area.y + area.height;
        let column = column.clamp(area.x, right.saturating_sub(1));
        let row = row.clamp(area.y, bottom.saturating_sub(1));
        // A press outside the chat clears selection; drags outside it clamp to
        // the nearest edge so selection remains useful while scrolling.
        Some(ChatPosition {
            row: self.chat_visible_start + (row - area.y) as usize,
            column: (column - area.x) as usize,
        })
    }

    fn handle_branch_key(&mut self, key: KeyEvent) {
        let Some(mut view) = self.branch_view.take() else {
            return;
        };
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => return,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return,
            KeyCode::Up => view.select(false),
            KeyCode::Down => view.select(true),
            KeyCode::Home => view.selected = 0,
            KeyCode::End => view.selected = view.points.len().saturating_sub(1),
            KeyCode::PageUp => {
                view.selected = view.selected.saturating_sub(5);
            }
            KeyCode::PageDown => {
                view.selected = view
                    .selected
                    .saturating_add(5)
                    .min(view.points.len().saturating_sub(1));
            }
            KeyCode::Enter => {
                let Some(point) = view.points.get(view.selected).cloned() else {
                    self.branch_view = Some(view);
                    return;
                };
                let mut session = self.session.clone();
                let result = session.branch_at(&point.id).and_then(|()| {
                    if session.is_persisted() {
                        session.begin_agent_tree()?;
                    }
                    Ok(())
                });
                match result {
                    Ok(()) => {
                        self.install_session(session);
                        self.push_chat(ChatItem::System {
                            name: "session".into(),
                            params: String::new(),
                            body: format!("Branched at: {}", point.text),
                            timing: Timing::new(0, 0),
                        });
                        return;
                    }
                    Err(error) => view.message = Some(format!("Could not branch: {error:#}")),
                }
            }
            _ => {}
        }
        self.branch_view = Some(view);
    }

    fn is_active_session(&self, info: &SessionInfo) -> bool {
        // An explicit --session path can use a symlink or `..` whereas the
        // picker lists the same session under its storage path.
        info.id == self.session.id() || Some(info.path.as_path()) == self.session.file()
    }

    fn handle_session_key(&mut self, key: KeyEvent) {
        let cwd = self.session.cwd().to_owned();
        let custom = self.session.custom_session_dir().map(Path::to_owned);
        let data_dir = self.provider_data_dir.clone();
        let Some(mut view) = self.session_view.take() else {
            return;
        };
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return;
        }

        if let Some(path) = view.pending_delete.take() {
            if matches!(key.code, KeyCode::Char('y' | 'Y'))
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                let message = match session::delete_archive(&path) {
                    Ok(()) => "Archived session permanently deleted.".into(),
                    Err(error) => format!("Could not delete archive: {error:#}"),
                };
                view.reload(&cwd, custom.as_deref(), &data_dir);
                view.message = Some(message);
            } else {
                view.message = Some("Deletion cancelled.".into());
            }
            self.session_view = Some(view);
            return;
        }

        if let Some(input) = view.input.as_mut() {
            match key.code {
                KeyCode::Esc => {
                    view.input = None;
                    view.rename_path = None;
                }
                KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    view.input = None;
                    view.rename_path = None;
                }
                KeyCode::Enter => {
                    let name = std::mem::take(input);
                    let path = view.rename_path.take();
                    let message = if let Some(path) = path {
                        let result = SessionManager::open(&path, custom.as_deref())
                            .and_then(|mut session| session.set_name(&name));
                        Some(match result {
                            Ok(()) => format!("Renamed session to {name}."),
                            Err(error) => format!("Could not rename session: {error:#}"),
                        })
                    } else {
                        None
                    };
                    view.input = None;
                    view.reload(&cwd, custom.as_deref(), &data_dir);
                    view.message = message;
                }
                KeyCode::Backspace => {
                    pop_grapheme(input);
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.clear();
                }
                KeyCode::Char(character)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    input.push(character);
                }
                _ => {}
            }
            self.session_view = Some(view);
            return;
        }

        match key.code {
            KeyCode::Esc => return,
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => return,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return,
            KeyCode::Up => view.select(false),
            KeyCode::Down => view.select(true),
            KeyCode::Home => view.selected = 0,
            KeyCode::End => view.selected = view.sessions.len().saturating_sub(1),
            KeyCode::PageUp => view.selected = view.selected.saturating_sub(5),
            KeyCode::PageDown => {
                view.selected = view
                    .selected
                    .saturating_add(5)
                    .min(view.sessions.len().saturating_sub(1));
            }
            KeyCode::Tab => {
                view.all = !view.all;
                view.selected = 0;
                view.reload(&cwd, custom.as_deref(), &data_dir);
            }
            KeyCode::Char('a') | KeyCode::Char('A') => {
                view.show_archived = !view.show_archived;
                view.selected = 0;
                let showing = view.show_archived;
                view.reload(&cwd, custom.as_deref(), &data_dir);
                view.message = Some(if showing {
                    "Showing archived sessions.".into()
                } else {
                    "Hiding archived sessions.".into()
                });
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                view.reload(&cwd, custom.as_deref(), &data_dir)
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                self.start_new_session();
                return;
            }
            KeyCode::Char('e') | KeyCode::Char('E') => {
                if let Some(info) = view.selected().cloned() {
                    if info.archived {
                        view.message = Some("Archived sessions cannot be renamed.".into());
                    } else if self.is_active_session(&info) {
                        view.message = Some("Cannot rename the active session.".into());
                    } else {
                        view.input = Some(info.name.unwrap_or_default());
                        view.rename_path = Some(info.path);
                    }
                }
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                if let Some(info) = view.selected().cloned() {
                    if info.archived {
                        view.pending_delete = Some(info.path);
                        view.message = Some(
                            "Permanently delete archive? y=yes | any other key cancels".into(),
                        );
                    } else if self.is_active_session(&info) {
                        view.message = Some("Cannot archive the active session.".into());
                    } else {
                        let message = match session::archive(&info, &data_dir) {
                            Ok(path) => format!("Session archived to {}.", path.display()),
                            Err(error) => format!("Could not archive session: {error:#}"),
                        };
                        view.reload(&cwd, custom.as_deref(), &data_dir);
                        view.message = Some(message);
                    }
                }
            }
            KeyCode::Enter => {
                if let Some(info) = view.selected().cloned() {
                    if info.archived {
                        let archive_cwd = if info.cwd == cwd.to_string_lossy() {
                            cwd.clone()
                        } else {
                            PathBuf::from(&info.cwd)
                        };
                        let restore_custom = if archive_cwd == cwd {
                            custom.as_deref()
                        } else {
                            None
                        };
                        match session::restore_archive(
                            &info.path,
                            &archive_cwd,
                            restore_custom,
                            &data_dir,
                        )
                        .and_then(|path| {
                            SessionManager::open_with_fallback_cwd(
                                &path,
                                restore_custom,
                                &archive_cwd,
                            )
                        }) {
                            Ok(session) => {
                                self.install_session(session);
                                return;
                            }
                            Err(error) => {
                                view.message = Some(format!("Could not restore archive: {error:#}"))
                            }
                        }
                    } else {
                        match SessionManager::open_with_fallback_cwd(
                            &info.path,
                            custom.as_deref(),
                            &cwd,
                        ) {
                            Ok(session) => {
                                self.install_session(session);
                                return;
                            }
                            Err(error) => {
                                view.message = Some(format!("Could not open session: {error:#}"))
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        self.session_view = Some(view);
    }

    fn handle_provider_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.provider_view = None;
            return;
        }
        if self
            .provider_view
            .as_ref()
            .is_some_and(|view| view.input.is_some())
        {
            self.handle_provider_login_key(key);
            return;
        }

        let data_dir = self.provider_data_dir.clone();
        let Some(view) = self.provider_view.as_ref() else {
            return;
        };
        let provider = view.statuses.get(view.selected).cloned();
        let mut message = None;

        match key.code {
            KeyCode::Esc => {
                self.provider_view = None;
                return;
            }
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.provider_view = None;
                return;
            }
            KeyCode::Up => {
                if let Some(view) = self.provider_view.as_mut() {
                    view.select(false);
                }
                return;
            }
            KeyCode::Down => {
                if let Some(view) = self.provider_view.as_mut() {
                    view.select(true);
                }
                return;
            }
            KeyCode::Home | KeyCode::End => {
                if let Some(view) = self.provider_view.as_mut() {
                    view.selected = if key.code == KeyCode::Home {
                        0
                    } else {
                        view.statuses.len().saturating_sub(1)
                    };
                }
                return;
            }
            KeyCode::PageUp => {
                if let Some(view) = self.provider_view.as_mut() {
                    view.selected = view.selected.saturating_sub(5);
                }
                return;
            }
            KeyCode::PageDown => {
                if let Some(view) = self.provider_view.as_mut() {
                    view.selected = view
                        .selected
                        .saturating_add(5)
                        .min(view.statuses.len().saturating_sub(1));
                }
                return;
            }
            KeyCode::Enter => {
                if let Some(provider) = provider.as_ref().filter(|provider| provider.logged_in) {
                    if let Some(view) = self.provider_view.as_mut() {
                        view.message = Some(format!(
                            "Already logged in to {}. Press l to log out before logging in again.",
                            provider.name
                        ));
                    }
                    return;
                }
                if let Some(view) = self.provider_view.as_mut() {
                    if view.selected_id().as_deref() == Some("openai-plan") {
                        match providers::begin_openai_plan_login() {
                            Ok((url, verifier, state)) => {
                                view.oauth_verifier = Some(verifier);
                                view.oauth_state = Some(state);
                                view.input = Some(String::new());
                                view.message = Some(format!(
                                    "Open this URL to sign in, then paste the callback URL:\n{url}"
                                ));
                            }
                            Err(error) => {
                                view.message =
                                    Some(format!("Could not start OpenAI Plan login: {error:#}"))
                            }
                        }
                        return;
                    }
                    let custom_url = view
                        .selected_id()
                        .is_some_and(|id| providers::has_custom_base_url(&id));
                    view.entering_base_url = custom_url;
                    view.base_url = view
                        .selected_id()
                        .and_then(|id| providers::base_url(&data_dir, &id));
                    view.input = if custom_url {
                        Some(view.base_url.clone().unwrap_or_default())
                    } else {
                        Some(String::new())
                    };
                    view.message = None;
                }
                return;
            }
            KeyCode::Char('l') | KeyCode::Char('L') => {
                if let Some(provider) = provider {
                    if !provider.logged_in {
                        message = Some(format!("{} is not logged in", provider.name));
                    } else {
                        message = Some(match providers::logout(&data_dir, &provider.id) {
                            Ok(()) => format!("Logged out of {}", provider.name),
                            Err(error) => format!("Logout failed: {error:#}"),
                        });
                    }
                }
            }
            KeyCode::Char('h') | KeyCode::Char('H') => {
                if let Some(provider) = provider {
                    let hidden = !provider.models_hidden;
                    message = Some(
                        match providers::set_provider_hidden(&data_dir, &provider.id, hidden) {
                            Ok(hidden) => format!(
                                "{} models {} in /models",
                                provider.name,
                                if hidden { "hidden" } else { "shown" }
                            ),
                            Err(error) => format!("Could not change model visibility: {error:#}"),
                        },
                    );
                }
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                if let Some(provider) = provider {
                    message = Some(match providers::refresh(&data_dir, &provider.id) {
                        Ok(report) => format!(
                            "Refreshed {} | {} models from {}",
                            provider.name, report.model_count, report.endpoint
                        ),
                        Err(error) => format!("Refresh failed: {error:#}"),
                    });
                }
            }
            _ => {}
        }

        if let Some(view) = self.provider_view.as_mut() {
            view.reload(&data_dir);
            view.message = message;
        }
    }

    fn handle_provider_login_key(&mut self, key: KeyEvent) {
        let data_dir = self.provider_data_dir.clone();
        let mut submit = None;
        {
            let Some(view) = self.provider_view.as_mut() else {
                return;
            };
            let Some(input) = view.input.as_mut() else {
                return;
            };
            match key.code {
                KeyCode::Esc => {
                    view.input = None;
                    view.oauth_verifier = None;
                    view.oauth_state = None;
                    view.entering_base_url = false;
                    view.base_url = None;
                    view.message = None;
                }
                KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    view.input = None;
                    view.oauth_verifier = None;
                    view.oauth_state = None;
                    view.entering_base_url = false;
                    view.base_url = None;
                    view.message = None;
                }
                KeyCode::Enter => {
                    submit = Some(std::mem::take(input));
                }
                KeyCode::Backspace => {
                    pop_grapheme(input);
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.clear();
                }
                KeyCode::Char(character)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    input.push(character);
                }
                _ => {}
            }
        }

        if let Some(api_key) = submit {
            let Some(mut view) = self.provider_view.take() else {
                return;
            };
            if view.entering_base_url {
                let provider_id = view.selected_id();
                let result = provider_id
                    .as_deref()
                    .map(|id| providers::normalize_base_url(id, &api_key));
                match result {
                    Some(Ok(url)) => {
                        view.base_url = Some(url);
                        view.entering_base_url = false;
                        view.input = Some(String::new());
                        view.message =
                            Some("Enter an API key or leave it blank for a local gateway.".into());
                    }
                    Some(Err(error)) => {
                        let name = view
                            .statuses
                            .iter()
                            .find(|status| provider_id.as_deref() == Some(status.id.as_str()))
                            .map_or("provider", |status| status.name.as_str());
                        view.input = Some(api_key);
                        view.message = Some(format!("Invalid {name} URL: {error:#}"));
                    }
                    None => {
                        view.input = None;
                        view.entering_base_url = false;
                        view.message = Some("Login failed: no provider selected".into());
                    }
                }
                self.provider_view = Some(view);
                return;
            }
            let provider = view.selected_id().and_then(|id| {
                view.statuses
                    .iter()
                    .find(|status| status.id == id)
                    .map(|status| status.name.clone())
            });
            let result = if let (Some(verifier), Some(state)) =
                (view.oauth_verifier.take(), view.oauth_state.take())
            {
                Some(providers::complete_openai_plan_login(
                    &data_dir, &api_key, &verifier, &state,
                ))
            } else {
                view.selected_id().map(|id| {
                    providers::login_with_base_url(
                        &data_dir,
                        &id,
                        &api_key,
                        view.base_url.as_deref(),
                    )
                })
            };
            view.input = None;
            view.oauth_verifier = None;
            view.oauth_state = None;
            view.base_url = None;
            view.reload(&data_dir);
            view.message = match (provider, result) {
                (Some(name), Some(Ok(()))) => {
                    Some(format!("Logged in to {name} | press r to refresh"))
                }
                (Some(_), Some(Err(error))) => Some(format!("Login failed: {error:#}")),
                _ => Some("Login failed: no provider selected".to_owned()),
            };
            self.provider_view = Some(view);
        }
    }

    /// Both Ctrl+C and manual compaction interrupt the current request.
    /// Preserve partial history and return undelivered input to the editor.
    fn interrupt_run(&mut self) {
        self.harness.cancel();
        self.subagent_wake_suppressed = true;
        self.commit_partial_stream(&[]);
        self.tps.start_message();
        self.restore_queued_drafts();
        self.pause_interrupted_goal("the run was interrupted");
        self.abort_live_tools();
        self.push_chat(ChatItem::Error {
            source: "aborted".into(),
            body: "Request aborted.".into(),
            timing: Timing::new(0, 0),
        });
        self.status.state = SessionState::Done;
    }

    fn cancel(&mut self) {
        if !self.editor.is_empty() {
            self.reset_prompt_history();
            self.editor.clear();
        } else if self.harness.is_running() {
            self.interrupt_run();
        } else if self.compaction.is_some() {
            self.stop_compaction();
            self.pause_interrupted_goal("compaction was cancelled");
        } else if self.goal_evaluation.is_some() {
            self.pause_interrupted_goal("the run was interrupted");
            self.clear_evaluating_state();
        } else {
            self.should_quit = true;
        }
    }

    fn scroll_chat_up(&mut self, lines: usize) {
        self.chat_scroll.scroll_up(lines);
    }

    fn scroll_chat_down(&mut self, lines: usize) {
        self.chat_scroll.scroll_down(lines);
    }

    fn handle_tree_key(&mut self, key: KeyEvent) {
        let Some(mut view) = self.tree_view.take() else {
            return;
        };
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => return,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return,
            KeyCode::Up => view.move_selection(false),
            KeyCode::Down => view.move_selection(true),
            KeyCode::PageUp => view.select(view.selected.saturating_sub(5)),
            KeyCode::PageDown => view.select(view.selected.saturating_add(5)),
            KeyCode::Home => view.select(0),
            KeyCode::End => view.select(view.entries.len().saturating_sub(1)),
            KeyCode::Char(' ') => view.toggle_selected(&self.session),
            KeyCode::Tab => view.toggle_tools(&self.session),
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                let Some(id) = view.selected_id().map(str::to_owned) else {
                    self.tree_view = Some(view);
                    return;
                };
                let mut session = self.session.clone();
                let result = session.navigate_to(&id).and_then(|text| {
                    if session.is_persisted() {
                        session.begin_agent_tree()?;
                    }
                    Ok(text)
                });
                match result {
                    Ok(editor_text) => {
                        self.install_session(session);
                        if let Some(text) = editor_text {
                            self.editor.set_text(&text);
                        }
                    }
                    Err(error) => {
                        self.show_error(format!("Could not fork at the selected entry: {error:#}"))
                    }
                }
                return;
            }
            KeyCode::Enter => {
                let Some(id) = view.selected_id().map(str::to_owned) else {
                    self.tree_view = Some(view);
                    return;
                };
                let mut session = self.session.clone();
                let result = session.jump_to(&id).and_then(|()| {
                    if session.is_persisted() {
                        session.begin_agent_tree()?;
                    }
                    Ok(())
                });
                match result {
                    Ok(()) => self.install_session(session),
                    Err(error) => {
                        self.show_error(format!("Could not jump to the selected entry: {error:#}"))
                    }
                }
                return;
            }
            _ => {}
        }
        self.tree_view = Some(view);
    }

    fn toggle_selected_model_visibility(&mut self) {
        let Some(MenuAction::Model { provider, id, .. }) = self
            .menu
            .as_ref()
            .and_then(Menu::selected_item)
            .map(|item| item.action.clone())
        else {
            return;
        };
        let hidden = !self.model_visibility.model_hidden(&provider, &id);
        if let Err(error) =
            providers::set_model_hidden(&self.provider_data_dir, &provider, &id, hidden)
        {
            self.push_chat(ChatItem::Error {
                source: "models".into(),
                body: format!("Could not change model visibility: {error:#}"),
                timing: Timing::new(0, 0),
            });
        }
        self.model_visibility = providers::model_visibility(&self.provider_data_dir);
        self.rebuild_menu_preserving_selection();
    }

    fn rebuild_menu_preserving_selection(&mut self) {
        let selected = self.menu.as_ref().map(Menu::selected_index).unwrap_or(0);
        self.menu_key = None;
        self.sync_menu();
        if let Some(menu) = &mut self.menu {
            menu.select_index(selected);
        }
    }

    /// A sole free-form placeholder leaves the arrow keys to the editor.
    fn menu_takes_arrows(&self) -> bool {
        self.menu
            .as_ref()
            .is_some_and(|menu| !menu.sole_placeholder())
    }

    fn select_menu(&mut self, forward: bool) {
        if let Some(menu) = &mut self.menu {
            menu.select(forward);
        }
    }

    fn select_menu_page(&mut self, forward: bool) {
        if let Some(menu) = &mut self.menu {
            menu.select_page(forward, 5);
        }
    }

    fn select_menu_first(&mut self) {
        if let Some(menu) = &mut self.menu {
            menu.select_first();
        }
    }

    fn select_menu_last(&mut self) {
        if let Some(menu) = &mut self.menu {
            menu.select_last();
        }
    }

    fn accept_menu(&mut self) {
        if self.placeholder_fill.is_some() {
            self.submit();
            return;
        }
        let Some(action) = self.menu.as_ref().and_then(Menu::selected_action) else {
            return;
        };
        match action {
            MenuAction::Command(command) => {
                let full_text = command_invocation(command, self.editor.text());
                self.execute_command(command, &full_text);
            }
            MenuAction::Argument {
                command,
                value,
                placeholder,
            } => {
                self.apply_argument_completion(command, &value, placeholder);
                if !placeholder {
                    let full_text = command_invocation(command, self.editor.text());
                    self.execute_command(command, &full_text);
                }
            }
            MenuAction::InsertFile {
                start,
                value,
                append_space,
                cursor_back,
            } => self.apply_file_completion(start, &value, append_space, cursor_back),
            MenuAction::Model {
                provider,
                id,
                name,
                context_window,
                max_context_window,
                ..
            } => self.apply_model_selection(provider, id, name, context_window, max_context_window),
        }
    }

    /// Tab accepts the highlighted completion without executing it.
    fn complete_menu(&mut self) {
        let Some(action) = self.menu.as_ref().and_then(Menu::selected_action) else {
            return;
        };
        match action {
            MenuAction::Command(command) => self.complete_command(command),
            MenuAction::Argument {
                command,
                value,
                placeholder,
            } => {
                self.apply_argument_completion(command, &value, placeholder);
            }
            MenuAction::InsertFile {
                start,
                value,
                append_space,
                cursor_back,
            } => self.apply_file_completion(start, &value, append_space, cursor_back),
            MenuAction::Model {
                provider,
                id,
                name,
                context_window,
                max_context_window,
                ..
            } => self.apply_model_selection(provider, id, name, context_window, max_context_window),
        }
    }

    fn complete_command(&mut self, command: &'static str) {
        // Tab changes the filter into a slash command, but the original
        // draft remains recoverable until execution or dismissal.
        self.command_menu = false;
        let invocation = command_invocation(command, self.editor.text());
        let completed = if invocation.contains(char::is_whitespace) {
            invocation
        } else {
            format!("{invocation} ")
        };
        self.reset_prompt_history();
        self.editor.set_text(&completed);
        self.editor.set_cursor(completed.len());
        self.menu = None;
        self.menu_key = None;
        self.sync_menu();
    }

    fn apply_argument_completion(&mut self, command: &'static str, value: &str, placeholder: bool) {
        let text = self.editor.text().to_owned();
        let cursor = self.editor.cursor();
        let Some(start) = argument_token_start(&text, cursor) else {
            return;
        };
        let insertion = if placeholder {
            String::new()
        } else {
            format!("{value} ")
        };
        let new_cursor = start + insertion.len();
        self.reset_prompt_history();
        self.editor.replace_before_cursor(start, &insertion);
        self.editor.set_cursor(new_cursor);
        self.menu = None;
        self.menu_key = None;
        if placeholder {
            let description = commands::find(command)
                .and_then(|command| {
                    command
                        .arguments()
                        .iter()
                        .find(|argument| argument.value == value)
                })
                .map(|argument| argument.description.to_owned())
                .unwrap_or_default();
            self.placeholder_fill = Some(PlaceholderFill {
                command,
                value: value.to_owned(),
                description,
            });
        } else {
            self.placeholder_fill = None;
        }
        self.sync_menu();
    }

    fn apply_file_completion(
        &mut self,
        start: usize,
        value: &str,
        append_space: bool,
        cursor_back: usize,
    ) {
        let text = self.editor.text();
        let mut end = self.editor.cursor();
        // Directory completion leaves the cursor inside the quotes. Consume
        // the closing quote when completing the next path component.
        if text[start..].starts_with("@\"") && text[end..].starts_with('"') {
            end += 1;
        }
        let mut insertion = value.to_owned();
        if append_space {
            if text[end..].starts_with(' ') {
                end += 1;
            }
            insertion.push(' ');
        }
        let cursor = start + insertion.len().saturating_sub(cursor_back);
        self.reset_prompt_history();
        self.editor.replace_range(start..end, &insertion);
        self.editor.set_cursor(cursor);
        self.menu = None;
        self.menu_key = None;
        if append_space {
            self.close_menu();
        }
    }

    fn apply_model_selection(
        &mut self,
        provider: String,
        id: String,
        name: String,
        context_window: Option<u64>,
        max_context_window: Option<u64>,
    ) {
        let model = self
            .model_choices
            .iter()
            .find(|model| model.provider == provider && model.id == id)
            .cloned()
            .unwrap_or_else(|| ModelChoice {
                provider,
                provider_name: String::new(),
                id,
                name,
                context_window,
                max_context_window,
                max_tokens: None,
                input_cost: 0.0,
                output_cost: 0.0,
                cache_read_cost: 0.0,
                cache_write_cost: 0.0,
                thinking_levels: Vec::new(),
                default_thinking_level: String::new(),
                apis: std::collections::BTreeMap::new(),
                input: Vec::new(),
            });
        self.select_model(model);
        self.close_menu();
    }

    pub(crate) fn open_tree(&mut self) {
        self.tree_view = TreeView::open(&self.session);
        if self.tree_view.is_none() {
            self.push_chat(ChatItem::System {
                name: "session".into(),
                params: "tree".into(),
                body: "No session entries to show.".into(),
                timing: Timing::new(0, 0),
            });
        }
    }

    fn execute_command(&mut self, name: &'static str, full_text: &str) {
        self.editor.clear();
        self.close_menu();
        self.reset_prompt_history();
        if let Some(command) = commands::find(name) {
            if command.saves_history() {
                self.remember_command(full_text);
            }
            command.execute(self, full_text);
        }
        // /models leaves the model picker in the prompt box and restores the
        // saved draft when that picker closes.
        if name != "models" || self.editor.is_empty() {
            self.restore_command_draft();
        }
    }

    fn follow_up_submit(&mut self) {
        if self.editor.text().trim().is_empty() {
            return;
        }
        if self.harness.is_running() {
            self.queue_prompt(QueueKind::FollowUp);
            return;
        }
        self.submit();
    }

    fn submit(&mut self) {
        if self.editor.text().trim().is_empty() {
            return;
        }
        // Slash commands run directly even when no completion menu is open.
        if let Some((command, full_text)) = slash_invocation(self.editor.text()) {
            self.clear_selection();
            self.execute_command(command, &full_text);
            return;
        }
        if self.harness.is_running() {
            self.queue_prompt(QueueKind::Steer);
            return;
        }
        if self.compaction.is_some() {
            self.chat.push(ChatItem::System {
                name: "compaction".into(),
                params: String::new(),
                body: "Wait for compaction to finish before sending another prompt.".into(),
                timing: Timing::new(0, 0),
            });
            return;
        }
        self.reset_prompt_history();
        self.clear_selection();
        let prompt = self.editor.take();
        let prompt = prompt.trim_end().to_owned();
        let (prompt_text, images) =
            crate::images::extract_prompt_images(&prompt, self.session.cwd()).into_prompt(prompt);
        self.push_chat(ChatItem::user_with_images(prompt_text.clone(), images));
        self.dispatch_prompt(&prompt_text);
    }

    fn dispatch_prompt(&mut self, prompt: &str) {
        self.goal_pending_eval = false;
        self.goal_pending_continuation = None;
        self.goal_last_turn_used_tools = false;
        self.run_prompt(prompt);
    }

    // Resuming after forced compaction replaces the worker, not the turn.
    // Keep both tool-use evidence and goals queued during the interrupted turn.
    fn run_prompt(&mut self, prompt: &str) {
        // Configured defaults and models inherited by /new or /clear did not
        // pass through the picker. Bind them to this branch before first use.
        if self.current_model.is_some() && self.session.model().is_none() {
            self.record_model();
            if self.session.thinking_level().is_none() {
                self.record_thinking_level();
            }
        }
        self.ensure_agent_tree();
        self.subagent_wake_suppressed = false;
        self.chat_scroll.scroll_to_bottom();
        self.tps.start_message();
        self.status.state = SessionState::Working;
        let model = self.current_model.clone();
        let session_id = self.session.id().to_owned();
        let session_file = self.session.file().map(Path::to_owned);
        let cwd = self.session.cwd().to_owned();
        let data_dir = self.provider_data_dir.clone();
        let config_dir = self.config_dir.clone();
        let thinking_level = self.status.thinking_level.clone();
        let system_prompt = self
            .session
            .compaction_system_prompt()
            .unwrap_or_else(|| crate::system_prompt::build(&cwd, &data_dir));
        let force_compaction_tokens = model
            .as_ref()
            .and_then(compaction::CompactionBudget::from_model)
            .map(|budget| budget.force_trigger_tokens())
            .filter(|limit| *limit > 0);
        let responses = self.harness.submit_with_context(HarnessContext {
            prompt,
            history: &self.chat,
            model: model.as_ref(),
            session_id: &session_id,
            session_file: session_file.as_deref(),
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &config_dir,
            thinking_level: &thinking_level,
            system_prompt: &system_prompt,
            subagents: Some(self.subagents.clone()),
            force_compaction_tokens,
        });
        if !self.harness.is_running() {
            self.finish_goal_turn(&responses);
        }
        for response in responses {
            self.push_chat(response);
        }
        if let Some(metrics) = self.harness.take_metrics() {
            self.apply_metrics(metrics);
        }
        self.status.state = if self.harness.is_running() {
            SessionState::Working
        } else {
            SessionState::Done
        };
        if self.status.state == SessionState::Done {
            self.maybe_compact();
        }
    }

    fn last_request_failed_or_aborted(&self) -> bool {
        let Some(last_user) = self
            .chat
            .iter()
            .rposition(|item| item.user_text().is_some())
        else {
            return false;
        };
        let trailing = self
            .chat
            .iter()
            .skip(last_user + 1)
            .filter(|item| {
                !matches!(item, ChatItem::System { .. } | ChatItem::Command(_))
                    && !item.is_tool_notice()
            })
            .collect::<Vec<_>>();
        match trailing.last() {
            Some(ChatItem::Assistant(_)) => false,
            Some(ChatItem::Error { source, .. }) if source == "aborted" => true,
            Some(ChatItem::Error { source, .. }) if source.starts_with("provider") => true,
            Some(ChatItem::Error { .. }) => !trailing
                .iter()
                .any(|item| matches!(item, ChatItem::Assistant(_) | ChatItem::ToolCall { .. })),
            Some(
                ChatItem::ToolCall { .. } | ChatItem::ToolCallStream { .. } | ChatItem::Thinking(_),
            )
            | None => true,
            Some(
                ChatItem::User(_)
                | ChatItem::UserWithImages { .. }
                | ChatItem::Context(_)
                | ChatItem::System { .. }
                | ChatItem::Command(_),
            ) => false,
        }
    }

    pub(crate) fn retry_last_request(&mut self) {
        if self.harness.is_running() || self.compaction.is_some() {
            return;
        }
        if !self.last_request_failed_or_aborted() {
            return;
        }
        let Some(prompt) = self
            .chat
            .iter()
            .rev()
            .find_map(|item| item.user_text().map(str::to_owned))
        else {
            return;
        };
        // Re-issue the model request against the transcript as it stands. The
        // failed or aborted history stays in place, so the model sees the same
        // messages as the previous attempt.
        self.dispatch_prompt(&prompt);
    }
}

fn thinking_levels(model: &ModelChoice) -> Vec<String> {
    let mut levels = if model.thinking_levels.is_empty() {
        providers::DEFAULT_THINKING_LEVELS
            .iter()
            .map(|level| (*level).to_owned())
            .collect()
    } else {
        model.thinking_levels.clone()
    };
    levels.sort_by_key(|level| thinking_level_rank(level));
    levels
}

fn thinking_level_rank(level: &str) -> usize {
    match level {
        "off" => 0,
        "minimal" => 1,
        "low" => 2,
        "medium" => 3,
        "high" => 4,
        "xhigh" => 5,
        "max" => 6,
        _ => usize::MAX,
    }
}

/// A live tool was interrupted before its completion event arrived. Persist the
/// partial output and mark the tool failed.
fn mark_tool_aborted(item: ChatItem) -> ChatItem {
    let ChatItem::ToolCall {
        id,
        name,
        arguments,
        mut result,
        images,
        timing,
        ..
    } = item
    else {
        return item;
    };
    if !result.contains("Command aborted") {
        if !result.trim().is_empty() && !result.ends_with('\n') {
            result.push('\n');
        }
        result.push_str("Command aborted");
    }
    ChatItem::ToolCall {
        id,
        name,
        arguments,
        result,
        images,
        is_error: true,
        timing,
    }
}

fn trim_live_tool_output(output: &mut String) {
    const MAX_LIVE_BYTES: usize = 50 * 1024;
    const MAX_LIVE_LINES: usize = 2_000;
    if output.len() > MAX_LIVE_BYTES {
        let mut start = output.len() - MAX_LIVE_BYTES;
        while !output.is_char_boundary(start) {
            start += 1;
        }
        output.drain(..start);
    }
    let line_count = output.lines().count();
    if line_count > MAX_LIVE_LINES
        && let Some(start) = output
            .match_indices('\n')
            .nth(line_count - MAX_LIVE_LINES - 1)
            .map(|(index, _)| index + 1)
    {
        output.drain(..start);
    }
}

fn is_typing_key(key: &KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && matches!(
            key.code,
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
        )
}

fn pop_grapheme(text: &mut String) {
    if let Some((start, _)) = text.grapheme_indices(true).next_back() {
        text.truncate(start);
    }
}

fn navigation_key(key: KeyEvent) -> KeyEvent {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return key;
    }
    let code = match key.code {
        KeyCode::PageUp => KeyCode::Home,
        KeyCode::PageDown => KeyCode::End,
        KeyCode::Char('n') => KeyCode::Down,
        KeyCode::Char('p') => KeyCode::Up,
        _ => return key,
    };
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn slash_invocation(text: &str) -> Option<(&'static str, String)> {
    let text = text.trim();
    let name = text.strip_prefix('/')?.split_whitespace().next()?;
    let command = commands::find(name)?;
    Some((command.name(), text.to_owned()))
}

/// Keep the placeholder active only while editing the same command’s arguments.
fn placeholder_matches(text: &str, cursor: usize, command: &str) -> bool {
    let Some(rest) = text.strip_prefix('/') else {
        return false;
    };
    let name_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name_end = 1 + name_len;
    name_len < rest.len() && &rest[..name_len] == command && cursor > name_end
}

/// Start of the argument token under the cursor, after a slash command name.
fn argument_token_start(text: &str, cursor: usize) -> Option<usize> {
    let cursor = cursor.min(text.len());
    let rest = text.strip_prefix('/')?;
    let name_len = rest.find(char::is_whitespace)?;
    let name_end = 1 + name_len;
    if cursor <= name_end {
        return None;
    }
    let mut start = cursor;
    while start > name_end {
        let character = text[..start].chars().next_back()?;
        if character.is_whitespace() {
            break;
        }
        start -= character.len_utf8();
    }
    Some(start)
}

fn command_invocation(name: &str, input: &str) -> String {
    let args = input
        .split_once(char::is_whitespace)
        .map(|(_, args)| args.trim_start())
        .unwrap_or_default();
    if args.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {args}")
    }
}

pub fn project_label(directory: &Path) -> String {
    let mut names = directory
        .components()
        .rev()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name.to_string_lossy()),
            _ => None,
        });
    match (names.next(), names.next()) {
        (Some(last), Some(parent)) => format!("{parent}/{last}"),
        (Some(last), None) => last.into_owned(),
        _ => directory.display().to_string(),
    }
}

fn models_query(text: &str, cursor: usize) -> Option<&str> {
    let before = &text[..cursor.min(text.len())];
    before.strip_prefix("/models ")
}

fn build_new_server(form: &McpAddForm) -> anyhow::Result<mcp::NewServer> {
    let name = form.name.trim().to_owned();
    if name.is_empty() {
        anyhow::bail!("name is required");
    }
    let description = Some(form.description.trim().to_owned()).filter(|value| !value.is_empty());
    let transport = match form.transport {
        McpAddTransport::Stdio => {
            let command = form.command.trim().to_owned();
            if command.is_empty() {
                anyhow::bail!("command is required for a stdio server");
            }
            let args = if form.args.trim().is_empty() {
                Vec::new()
            } else {
                shell_words::split(form.args.trim())
                    .map_err(|error| anyhow::anyhow!("invalid args: {error}"))?
            };
            let env = parse_key_values(&form.env, false)
                .map_err(|error| anyhow::anyhow!("env: {error}"))?;
            let cwd = Some(form.cwd.trim().to_owned()).filter(|value| !value.is_empty());
            mcp::NewTransport::Stdio {
                command,
                args,
                env,
                cwd,
            }
        }
        McpAddTransport::Http => {
            let url = form.url.trim().to_owned();
            if url.is_empty() {
                anyhow::bail!("url is required for an HTTP server");
            }
            let headers = parse_key_values(&form.headers, true)
                .map_err(|error| anyhow::anyhow!("headers: {error}"))?;
            mcp::NewTransport::Http { url, headers }
        }
    };
    Ok(mcp::NewServer {
        name,
        scope: form.scope,
        transport,
        description,
    })
}

fn parse_key_values(
    input: &str,
    allow_colon: bool,
) -> std::result::Result<BTreeMap<String, String>, String> {
    let input = input.trim();
    let mut pairs = BTreeMap::new();
    if input.is_empty() {
        return Ok(pairs);
    }
    for segment in split_top_level_commas(input) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let split = if allow_colon {
            match (segment.find('='), segment.find(':')) {
                (Some(equals), Some(colon)) if colon < equals => segment.split_once(':'),
                (Some(_), _) => segment.split_once('='),
                (None, Some(_)) => segment.split_once(':'),
                _ => None,
            }
        } else {
            segment.split_once('=')
        }
        .ok_or_else(|| {
            format!(
                "expected NAME=VALUE for \"{segment}\"{}",
                if allow_colon { " (or NAME: VALUE)" } else { "" }
            )
        })?;
        let key = unquote(split.0.trim());
        if key.is_empty() {
            return Err(format!("empty name in \"{segment}\""));
        }
        let value = unquote(split.1.trim());
        pairs.insert(key, value);
    }
    Ok(pairs)
}

fn split_top_level_commas(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote = None::<char>;
    let mut escaped = false;
    for character in input.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        if quote.is_some() && character == '\\' {
            current.push(character);
            escaped = true;
            continue;
        }
        if let Some(active) = quote {
            if character == active {
                quote = None;
            }
            current.push(character);
        } else if character == '"' || character == '\'' {
            quote = Some(character);
            current.push(character);
        } else if character == ',' {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    parts.push(current);
    parts
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let first = value.chars().next();
        let last = value.chars().next_back();
        if matches!(
            (first, last),
            (Some('"'), Some('"')) | (Some('\''), Some('\''))
        ) {
            return value[1..value.len() - 1].to_owned();
        }
    }
    value.to_owned()
}

impl Drop for App {
    fn drop(&mut self) {
        self.harness.cancel();
        self.subagents.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{MouseEvent, MouseEventKind};

    #[derive(Debug)]
    struct RunningHarness {
        running: bool,
    }

    impl Harness for RunningHarness {
        fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
            Vec::new()
        }

        fn cancel(&mut self) {
            self.running = false;
        }

        fn is_running(&self) -> bool {
            self.running
        }
    }

    #[derive(Debug)]
    struct MetricsHarness {
        metrics: Option<RunMetrics>,
    }

    impl Harness for MetricsHarness {
        fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
            vec![ChatItem::Assistant("measured".into())]
        }

        fn cancel(&mut self) {}

        fn is_running(&self) -> bool {
            false
        }

        fn take_metrics(&mut self) -> Option<RunMetrics> {
            self.metrics.take()
        }
    }

    #[derive(Debug, Clone)]
    struct RetryHarness {
        attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fail_first: bool,
        histories: std::sync::Arc<std::sync::Mutex<Vec<Vec<ChatItem>>>>,
    }

    impl RetryHarness {
        fn new(fail_first: bool) -> Self {
            Self {
                attempts: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                fail_first,
                histories: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    impl Harness for RetryHarness {
        fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
            Vec::new()
        }

        fn submit_with_context(&mut self, context: HarnessContext<'_>) -> Vec<ChatItem> {
            self.histories
                .lock()
                .unwrap()
                .push(context.history.to_vec());
            let attempt = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if self.fail_first && attempt == 1 {
                vec![ChatItem::Error {
                    source: "provider returned 500".into(),
                    body: "temporary failure".into(),
                    timing: Timing::new(0, 0),
                }]
            } else {
                vec![ChatItem::Assistant(format!("reply {attempt}"))]
            }
        }

        fn cancel(&mut self) {}

        fn is_running(&self) -> bool {
            false
        }
    }

    #[derive(Debug, Default)]
    struct AsyncHarness {
        pending: Option<Vec<ChatItem>>,
        running: bool,
    }

    impl Harness for AsyncHarness {
        fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
            Vec::new()
        }

        fn submit_with_context(&mut self, _context: HarnessContext<'_>) -> Vec<ChatItem> {
            self.running = true;
            Vec::new()
        }

        fn poll_response(&mut self) -> Option<Vec<ChatItem>> {
            if self.running {
                self.running = false;
                self.pending.take()
            } else {
                None
            }
        }

        fn cancel(&mut self) {
            self.running = false;
        }

        fn is_running(&self) -> bool {
            self.running
        }
    }

    #[derive(Debug, Default)]
    struct StreamHarness {
        updates: std::collections::VecDeque<StreamUpdate>,
        done: Option<Vec<ChatItem>>,
        running: bool,
    }

    impl Harness for StreamHarness {
        fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
            Vec::new()
        }

        fn submit_with_context(&mut self, _context: HarnessContext<'_>) -> Vec<ChatItem> {
            self.running = true;
            Vec::new()
        }

        fn poll_stream(&mut self) -> Option<StreamUpdate> {
            self.updates.pop_front()
        }

        fn poll_response(&mut self) -> Option<Vec<ChatItem>> {
            let done = self.done.take();
            if done.is_some() {
                self.running = false;
            }
            done
        }

        fn cancel(&mut self) {
            self.running = false;
        }

        fn is_running(&self) -> bool {
            self.running
        }
    }

    #[derive(Debug, Default)]
    struct QueueLog {
        steered: Vec<String>,
        followed_up: Vec<String>,
    }

    #[derive(Debug, Default)]
    struct QueueHarness {
        running: bool,
        log: std::sync::Arc<std::sync::Mutex<QueueLog>>,
        updates: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<StreamUpdate>>>,
        pending: std::sync::Arc<std::sync::Mutex<Vec<(QueueKind, String)>>>,
    }

    impl Harness for QueueHarness {
        fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
            Vec::new()
        }

        fn submit_with_context(&mut self, _context: HarnessContext<'_>) -> Vec<ChatItem> {
            self.running = true;
            Vec::new()
        }

        fn poll_stream(&mut self) -> Option<StreamUpdate> {
            self.updates.lock().unwrap().pop_front()
        }

        fn cancel(&mut self) {
            self.running = false;
        }

        fn is_running(&self) -> bool {
            self.running
        }

        fn steer(&mut self, prompt: &str) -> bool {
            self.log.lock().unwrap().steered.push(prompt.to_owned());
            self.pending
                .lock()
                .unwrap()
                .push((QueueKind::Steer, prompt.to_owned()));
            true
        }

        fn follow_up(&mut self, prompt: &str) -> bool {
            self.log.lock().unwrap().followed_up.push(prompt.to_owned());
            self.pending
                .lock()
                .unwrap()
                .push((QueueKind::FollowUp, prompt.to_owned()));
            true
        }

        fn unqueue_last(&mut self) -> Option<(QueueKind, String)> {
            self.pending.lock().unwrap().pop()
        }
    }

    fn start_queue_run(app: &mut App) {
        app.handle_event(Event::Paste("first prompt".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.harness.is_running());
        assert!(app.editor.is_empty());
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn run_command(app: &mut App, input: &str) {
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        app.handle_event(Event::Paste(input.into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
    }

    #[test]
    fn enter_submits_and_shift_enter_inserts_newline() {
        let mut app = App::new("qw".into());
        let initial_items = app.chat.len();
        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char('i'), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::SHIFT));
        app.handle_event(key(KeyCode::Char('!'), KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "hi\n!");

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.editor.is_empty());
        assert_eq!(app.chat.len(), initial_items + 2);
        assert_eq!(app.chat[initial_items], ChatItem::User("hi\n!".into()));
    }

    #[test]
    fn history_restores_the_cursor_and_keeps_external_edits() {
        let mut app = App::new("qw".into());
        app.push_chat(ChatItem::User("previous".into()));
        app.editor.set_text("current draft");
        app.editor.set_cursor(4);
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.editor.cursor(), 4);
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        app.apply_external_edit("edited");
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "edited");
    }

    #[test]
    fn prompt_up_down_cycles_history_and_restores_the_draft() {
        let mut app = App::new("qw".into());
        app.chat.push(ChatItem::User("first prompt".into()));
        app.chat.push(ChatItem::User("second prompt".into()));
        app.editor.set_text("unfinished draft");

        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "second prompt");
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "first prompt");
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "second prompt");
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "unfinished draft");
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "unfinished draft");
    }

    #[test]
    fn saved_commands_join_the_prompt_history() {
        let mut app = App::new("qw".into());
        app.push_chat(ChatItem::User("a prompt".into()));
        run_command(&mut app, "aside why");
        run_command(&mut app, "goal status");
        run_command(&mut app, "retry");

        assert_eq!(
            app.prompt_history(),
            ["a prompt", "/aside why", "/goal status", "/retry"]
        );
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "/retry");
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "/goal status");
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "/aside why");
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "a prompt");
    }

    #[test]
    fn unsaved_commands_stay_out_of_the_prompt_history() {
        let mut app = App::new("qw".into());
        app.push_chat(ChatItem::User("a prompt".into()));
        run_command(&mut app, "ps");
        assert_eq!(app.prompt_history(), ["a prompt"]);
    }

    #[test]
    fn saved_commands_stay_out_of_the_chat_and_the_model_history() {
        let mut app = App::new("qw".into());
        app.push_chat(ChatItem::User("a prompt".into()));
        run_command(&mut app, "aside why");

        assert!(
            !app.session
                .chat_items()
                .iter()
                .any(|item| matches!(item, ChatItem::Command(_)))
        );
        assert_eq!(
            app.session.context_items(),
            [ChatItem::User("a prompt".into())]
        );
        assert!(!app.session.markdown().contains("/aside why"));
    }

    #[test]
    fn saved_commands_survive_a_session_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let sessions = directory.path().join("sessions");
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::new(&cwd, Some(&sessions), true));
        app.push_chat(ChatItem::User("a prompt".into()));
        run_command(&mut app, "goal status");

        let reopened = SessionManager::open(app.session.file().unwrap(), Some(&sessions)).unwrap();
        let mut resumed = App::new("qw".into());
        resumed.install_session(reopened);
        assert_eq!(resumed.prompt_history(), ["a prompt", "/goal status"]);
    }

    #[test]
    fn prompt_history_navigation_preserves_multiline_vertical_editing() {
        let mut app = App::new("qw".into());
        app.chat.push(ChatItem::User("old prompt".into()));
        app.editor.set_text("line one\nline two");
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "line one\nline two");
        assert_eq!(app.editor.cursor(), "line one".len());
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.editor.cursor(), "line one\nline two".len());
    }

    #[test]
    fn blank_prompts_are_not_submitted() {
        let mut app = App::new("qw".into());
        let initial_items = app.chat.len();
        app.handle_event(Event::Paste("  \n".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.chat.len(), initial_items);
    }

    #[test]
    fn streamed_output_and_reported_usage_feed_the_tps_meter() {
        let text = "a".repeat(400);
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([
                    StreamUpdate::Text(text.clone()),
                    StreamUpdate::Usage(200),
                ]),
                done: Some(vec![ChatItem::Assistant(text)]),
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hi".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.poll_harness();

        // 400 characters estimate 100 tokens, corrected up to the reported 200.
        assert!((app.status.tokens_per_second - 200.0 / 0.15).abs() < 1.0);
    }

    #[test]
    fn enter_queues_steering_and_alt_enter_queues_follow_ups_while_running() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(QueueLog::default()));
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(QueueHarness {
                running: false,
                log: std::sync::Arc::clone(&log),
                updates: std::sync::Arc::default(),
                pending: std::sync::Arc::default(),
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        start_queue_run(&mut app);

        app.handle_event(Event::Paste("steer one".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_event(Event::Paste("steer two".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_event(Event::Paste("later".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::ALT));

        assert!(app.editor.is_empty());
        assert_eq!(
            app.queued_messages(),
            vec![
                ("Steering", "steer one"),
                ("Steering", "steer two"),
                ("Follow-up", "later"),
            ]
        );
        let log = log.lock().unwrap();
        assert_eq!(log.steered, ["steer one", "steer two"]);
        assert_eq!(log.followed_up, ["later"]);
        // Queued prompts stay out of the chat until the harness delivers them.
        assert_eq!(
            app.chat
                .iter()
                .filter(|item| matches!(item, ChatItem::User(_)))
                .count(),
            1
        );
    }

    #[test]
    fn alt_up_pops_queued_messages_into_the_prompt_editor() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(QueueLog::default()));
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(QueueHarness {
                running: false,
                log: std::sync::Arc::clone(&log),
                updates: std::sync::Arc::default(),
                pending: std::sync::Arc::default(),
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        start_queue_run(&mut app);

        app.handle_event(Event::Paste("steer one".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_event(Event::Paste("follow later".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::ALT));
        app.handle_event(Event::Paste("draft reply".into()));

        app.handle_event(key(KeyCode::Up, KeyModifiers::ALT));
        assert_eq!(app.editor.text(), "follow later\ndraft reply");
        assert_eq!(app.editor.cursor(), "follow later".len());

        app.handle_event(key(KeyCode::Up, KeyModifiers::ALT));
        assert_eq!(app.editor.text(), "steer one\nfollow later\ndraft reply");
        assert!(app.queued_messages().is_empty());

        app.handle_event(key(KeyCode::Up, KeyModifiers::ALT));
        assert_eq!(app.editor.text(), "steer one\nfollow later\ndraft reply");

        let log = log.lock().unwrap();
        assert_eq!(log.steered, ["steer one"]);
        assert_eq!(log.followed_up, ["follow later"]);
    }

    #[test]
    fn delivered_queue_messages_become_user_chat_items_and_leave_the_queue() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(QueueLog::default()));
        let updates = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(QueueHarness {
                running: false,
                log,
                updates: std::sync::Arc::clone(&updates),
                pending: std::sync::Arc::default(),
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        start_queue_run(&mut app);
        app.handle_event(Event::Paste("steer one".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_event(Event::Paste("later".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::ALT));

        updates.lock().unwrap().extend([
            StreamUpdate::QueueDelivered(QueueKind::Steer, ChatItem::User("steer one".into())),
            StreamUpdate::QueueDelivered(QueueKind::FollowUp, ChatItem::User("later".into())),
        ]);
        app.poll_harness();

        assert!(app.queued_messages().is_empty());
        assert_eq!(app.chat.last(), Some(&ChatItem::User("later".into())));
        assert!(
            app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "steer one"))
        );
    }

    #[test]
    fn aborting_preserves_partial_streaming_text_and_thinking() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([
                    StreamUpdate::Thinking("plan".into()),
                    StreamUpdate::Text("partial answer".into()),
                ]),
                done: None,
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hello".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.poll_harness();

        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));

        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::Error { source, .. }) if source == "aborted"
        ));
        assert!(
            app.chat.iter().any(
                |item| matches!(item, ChatItem::Thinking(thinking) if thinking.text == "plan")
            )
        );
        assert!(
            app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::Assistant(text) if text == "partial answer"))
        );
        assert!(
            app.session.chat_items().iter().any(
                |item| matches!(item, ChatItem::Thinking(thinking) if thinking.text == "plan")
            )
        );
        assert!(
            app.session
                .chat_items()
                .iter()
                .any(|item| matches!(item, ChatItem::Assistant(text) if text == "partial answer"))
        );
    }

    #[test]
    fn aborting_persists_partial_live_tool_output() {
        let tool = |result: &str| ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_live".into(),
            name: "bash".into(),
            arguments: r#"{"command":"printf partial"}"#.into(),
            result: result.into(),
            is_error: false,
            timing: Timing::new(0, 0),
        };
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([
                    StreamUpdate::ToolStart(tool("")),
                    StreamUpdate::ToolOutput {
                        id: "call_live".into(),
                        delta: "partial".into(),
                    },
                ]),
                done: None,
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("run it".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.poll_harness();

        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));

        assert!(app.chat.iter().any(|item| {
            matches!(
                item,
                ChatItem::ToolCall { result, is_error: true, .. }
                    if result == "partial\nCommand aborted"
            )
        }));
        let persisted = app
            .session
            .chat_items()
            .into_iter()
            .filter(|item| matches!(item, ChatItem::ToolCall { id, .. } if id == "call_live"))
            .collect::<Vec<_>>();
        assert_eq!(persisted.len(), 1);
        assert!(matches!(
            &persisted[0],
            ChatItem::ToolCall { is_error: true, result, .. }
                if result == "partial\nCommand aborted"
        ));
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::Error { source, .. }) if source == "aborted"
        ));
    }

    #[test]
    fn ctrl_b_requests_detaching_a_running_bash_tool() {
        let mut app = App::new("qw".into());
        let token = app.subagents.processes().register_detach();
        assert!(!token.requested());
        app.handle_event(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(token.requested());
    }

    #[test]
    fn ctrl_c_clears_input_then_cancels_model_then_exits() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("draft".into()));
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.editor.is_empty());
        assert!(!app.should_quit());

        app.harness = Box::new(RunningHarness { running: true });
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.harness.is_running());
        assert!(!app.should_quit());
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::Error { source, .. }) if source == "aborted"
        ));

        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit());
    }

    #[test]
    fn chat_pages_and_mouse_wheel_scroll_from_the_bottom() {
        let mut app = App::new("qw".into());
        app.chat_scroll.update_metrics(100, 8);
        app.handle_event(key(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.chat_scroll.offset(), 8);
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.chat_scroll.offset(), 9);
        app.handle_event(key(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.chat_scroll.offset(), 1);
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.chat_scroll.offset(), 0);
    }

    #[test]
    fn new_tools_and_responses_do_not_snap_a_scrolled_view() {
        let tool = |result: &str| ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
            result: result.into(),
            is_error: false,
            timing: Timing::new(0, 0),
        };
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([
                    StreamUpdate::Thinking("plan".into()),
                    StreamUpdate::ToolQueued(tool("")),
                    StreamUpdate::ToolStart(tool("")),
                    StreamUpdate::ToolComplete(tool("ok")),
                    StreamUpdate::Item(ChatItem::Assistant("done".into())),
                ]),
                done: Some(vec![ChatItem::Assistant("done".into())]),
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("run it".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.chat_scroll.update_metrics(200, 10);
        app.chat_scroll.scroll_up(20);
        assert_eq!(app.chat_scroll.offset(), 20);

        app.poll_harness();
        assert_eq!(app.chat_scroll.offset(), 20);
        assert!(
            app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::ToolCall { result, .. } if result == "ok"))
        );
        assert!(
            app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::Assistant(text) if text == "done"))
        );
    }

    #[test]
    fn modal_list_scroll_moves_the_cursor() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        for (index, item) in [
            ChatItem::User("first".into()),
            ChatItem::Assistant("answer".into()),
            ChatItem::User("second".into()),
        ]
        .into_iter()
        .enumerate()
        {
            let _ = index;
            session.append_message(item).unwrap();
        }
        let mut app = App::new("qw".into());
        app.install_session(session);
        run_command(&mut app, "tree");
        let selected = app.tree_view.as_ref().unwrap().selected;
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.tree_view.as_ref().unwrap().selected, selected - 1);
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.tree_view.as_ref().unwrap().selected, selected);
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));

        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        run_command(&mut app, "providers");
        assert!(app.provider_view.as_ref().unwrap().statuses.len() > 1);
        assert_eq!(app.provider_view.as_ref().unwrap().selected, 0);
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.provider_view.as_ref().unwrap().selected, 1);
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.provider_view.as_ref().unwrap().selected, 0);
    }

    #[test]
    fn home_and_end_jump_to_chat_boundaries() {
        let mut app = App::new("qw".into());
        app.chat_scroll.update_metrics(100, 10);
        app.chat_scroll.scroll_to(50);
        app.chat_visible_start = 50;

        app.handle_event(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.chat_visible_start, 0);
        app.handle_event(key(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(app.chat_visible_start, 90);
    }

    #[test]
    fn ctrl_pages_jump_like_home_and_end() {
        let mut app = App::new("qw".into());
        app.chat_scroll.update_metrics(100, 10);
        app.chat_scroll.scroll_to(50);
        app.chat_visible_start = 50;

        app.handle_event(key(KeyCode::PageUp, KeyModifiers::CONTROL));
        assert_eq!(app.chat_visible_start, 0);
        app.handle_event(key(KeyCode::PageDown, KeyModifiers::CONTROL));
        assert_eq!(app.chat_visible_start, 90);

        app.handle_event(Event::Paste("/".into()));
        let last = app.menu().unwrap().items.len() - 1;
        app.handle_event(key(KeyCode::PageDown, KeyModifiers::CONTROL));
        assert_eq!(app.menu().unwrap().selected_index(), last);
        app.handle_event(key(KeyCode::PageUp, KeyModifiers::CONTROL));
        assert_eq!(app.menu().unwrap().selected_index(), 0);
    }

    #[test]
    fn mouse_drag_selects_chat_cells_and_click_clears_selection() {
        let mut app = App::new("qw".into());
        app.chat_area = Rect::new(0, 0, 20, 5);
        app.chat_visible_start = 10;
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 2,
            modifiers: KeyModifiers::NONE,
        }));
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 1,
            row: 4,
            modifiers: KeyModifiers::NONE,
        }));
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 1,
            row: 4,
            modifiers: KeyModifiers::NONE,
        }));

        let selection = app.chat_selection.unwrap();
        assert_eq!(
            selection.ordered(),
            (
                ChatPosition { row: 12, column: 5 },
                ChatPosition { row: 14, column: 1 },
            )
        );
        assert!(!selection.is_selecting());

        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_event(Event::Mouse(MouseEvent {
                kind,
                column: 3,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }));
        }
        assert!(app.chat_selection.is_none());

        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 25,
            row: 2,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.chat_selection.is_none());
    }

    #[test]
    fn typing_a_slash_opens_the_filtered_command_menu() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/tr".into()));
        let menu = app.menu().expect("command menu");
        assert_eq!(menu.kind, MenuKind::Commands);
        assert_eq!(menu.items[0].label, "tree");
        assert_eq!(app.editor.text(), "/tr");
    }

    #[test]
    fn home_and_end_jump_to_menu_edges() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/".into()));
        let first = app.menu().unwrap().items.first().unwrap().label.clone();
        let last = app.menu().unwrap().items.last().unwrap().label.clone();

        app.handle_event(key(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(
            app.menu().unwrap().items[app.menu().unwrap().selected_index()].label,
            last
        );
        app.handle_event(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(
            app.menu().unwrap().items[app.menu().unwrap().selected_index()].label,
            first
        );
    }

    #[test]
    fn tab_completes_a_slash_command_and_opens_its_arguments() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/goa".into()));
        assert!(
            app.menu()
                .is_some_and(|menu| menu.kind == MenuKind::Commands)
        );

        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "/goal ");
        let menu = app.menu().expect("argument menu");
        assert_eq!(menu.kind, MenuKind::Arguments);
        let labels = menu
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert!(labels.contains(&"status"));
        assert!(labels.contains(&"pause"));
        assert!(labels.contains(&"resume"));
        assert!(labels.contains(&"<goal>"));
    }

    #[test]
    fn enter_on_an_argument_executes_the_selected_subcommand() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/goal ".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));

        assert!(app.editor.is_empty());
        assert!(app.menu().is_none());
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::System { name, body, .. }
                if name == "goal" && body.contains("No goal set"))
        }));
    }

    #[test]
    fn tab_completes_an_argument_without_executing_it() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/goal ".into()));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));

        assert_eq!(app.editor.text(), "/goal resume ");
        assert!(app.menu().is_none());

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::System { name, body, .. }
                if name == "goal" && body.contains("No goal to resume"))
        }));
    }

    #[test]
    fn tab_on_a_placeholder_leaves_the_argument_blank_and_keeps_it_selected() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/goal ".into()));
        for _ in 0..3 {
            app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        }
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));

        assert_eq!(app.editor.text(), "/goal ");
        let menu = app.menu().expect("placeholder menu");
        assert_eq!(menu.kind, MenuKind::Arguments);
        assert_eq!(menu.items.len(), 1);
        assert_eq!(menu.items[menu.selected_index()].label, "<goal>");
    }

    #[test]
    fn placeholder_stays_selected_while_its_argument_is_typed() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/goal ".into()));
        for _ in 0..3 {
            app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        }
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        app.handle_event(Event::Paste("fix the failing test".into()));

        assert_eq!(app.editor.text(), "/goal fix the failing test");
        let menu = app.menu().expect("placeholder menu");
        assert_eq!(menu.kind, MenuKind::Arguments);
        assert_eq!(menu.items.len(), 1);
        assert_eq!(menu.items[menu.selected_index()].label, "<goal>");
        assert_eq!(menu.items[0].description, "Objective to work toward");

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.editor.is_empty());
        assert!(app.menu().is_none());
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::System { name, body, .. }
                if name == "goal" && body.contains("fix the failing test"))
        }));
    }

    #[test]
    fn arrows_move_the_prompt_cursor_under_a_sole_freeform_argument() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/goal ".into()));
        for _ in 0..3 {
            app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        }
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        app.handle_event(Event::Paste("first line".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::SHIFT));
        app.handle_event(Event::Paste("second line".into()));

        assert_eq!(app.editor.text(), "/goal first line\nsecond line");
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.editor.cursor(), "/goal first".len());
        assert!(app.menu().is_some_and(|menu| menu.sole_placeholder()));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.editor.cursor(), "/goal first line\nsecond line".len());
        assert!(app.menu().is_some_and(|menu| menu.sole_placeholder()));
    }

    #[test]
    fn arrows_keep_selecting_arguments_that_are_not_a_sole_placeholder() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/goal ".into()));
        assert!(!app.menu().expect("argument menu").sole_placeholder());
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            app.menu().unwrap().items[app.menu().unwrap().selected_index()].label,
            "pause"
        );
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(
            app.menu().unwrap().items[app.menu().unwrap().selected_index()].label,
            "status"
        );
    }

    #[test]
    fn placeholder_menu_closes_with_escape_and_clears_on_command_change() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/aside ".into()));
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        let menu = app.menu().expect("placeholder menu");
        assert_eq!(menu.items[menu.selected_index()].label, "<question>");

        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "/aside ");
        assert!(app.menu().is_none());

        app.handle_event(Event::Paste("why".into()));
        assert_eq!(app.editor.text(), "/aside why");
        assert!(app.menu().is_none());
    }

    #[test]
    fn tab_completes_the_selected_file() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("src")).unwrap();
        std::fs::write(directory.path().join("src/main.rs"), "").unwrap();

        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.handle_event(Event::Paste("look at @src/ma".into()));
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "look at @src/main.rs ");
        assert!(app.menu().is_none());
    }

    #[test]
    fn tab_selects_the_highlighted_model() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog(data.path(), "alpha", Some(128_000));
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        run_command(&mut app, "models");
        assert!(app.menu().is_some_and(|menu| menu.kind == MenuKind::Models));

        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            app.current_model.as_ref().map(|model| model.id.as_str()),
            Some("alpha")
        );
        assert!(app.editor.is_empty());
        assert!(app.menu().is_none());
    }

    #[test]
    fn slash_command_input_executes_when_there_is_no_menu() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/name my session".into()));
        assert!(app.menu().is_none());
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.editor.is_empty());
        assert_eq!(app.session.name().as_deref(), Some("my session"));
    }

    #[test]
    fn alt_x_toggles_the_command_menu() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        assert!(
            app.menu()
                .is_some_and(|menu| menu.kind == MenuKind::Commands)
        );
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        assert!(app.menu().is_none());
    }

    #[test]
    fn alt_x_preserves_the_draft_through_tab_execution_and_cancellation() {
        let mut app = App::new("qw".into());
        app.editor.set_text("draft text");
        app.editor.set_cursor(3);
        for exit in [KeyCode::Esc, KeyCode::Enter] {
            app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
            app.handle_event(Event::Paste("name".into()));
            app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
            app.handle_event(Event::Paste("new title".into()));
            app.handle_event(key(exit, KeyModifiers::NONE));
            assert_eq!(app.editor.text(), "draft text");
            assert_eq!(app.editor.cursor(), 3);
        }
        assert_eq!(app.session.name().as_deref(), Some("new title"));
    }

    #[test]
    fn an_unmatched_command_filter_never_becomes_a_prompt() {
        let mut app = App::new("qw".into());
        app.editor.set_text("keep this");
        run_command(&mut app, "unknown");
        assert!(app.chat.is_empty());
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.editor.text(), "keep this");
        assert!(!app.should_quit());
    }

    #[test]
    fn modal_paste_only_targets_the_active_field() {
        let mut app = App::new("qw".into());
        let data = tempfile::tempdir().unwrap();
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        app.editor.set_text("draft");
        run_command(&mut app, "providers");
        app.handle_event(Event::Paste("not a prompt".into()));
        app.handle_event(key(KeyCode::PageDown, KeyModifiers::CONTROL));
        let view = app.provider_view.as_mut().unwrap();
        assert_eq!(view.selected, view.statuses.len() - 1);
        view.input = Some(String::new());
        app.handle_event(Event::Paste("first\r\nsecond\u{7}👩‍💻\n".into()));
        app.handle_event(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(
            app.provider_view.as_ref().unwrap().input.as_deref(),
            Some("first second")
        );
        assert_eq!(app.editor.text(), "draft");
    }

    #[test]
    fn command_menu_saves_and_restores_the_prompt_draft() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("draft prompt".into()));
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        assert!(app.editor.is_empty());
        assert!(
            app.menu()
                .is_some_and(|menu| menu.kind == MenuKind::Commands)
        );

        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "draft prompt");

        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        app.handle_event(Event::Paste("tr".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "draft prompt");
    }

    #[test]
    fn ctrl_n_and_ctrl_p_move_like_arrows() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        assert_eq!(app.menu().unwrap().selected_index(), 0);
        app.handle_event(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.menu().unwrap().selected_index(), 1);
        app.handle_event(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.menu().unwrap().selected_index(), 2);
        app.handle_event(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.menu().unwrap().selected_index(), 1);
        app.handle_event(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.menu().unwrap().selected_index(), 0);
    }

    #[test]
    fn ctrl_g_closes_the_command_menu_and_restores_the_draft() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("draft prompt".into()));
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        assert!(app.menu().is_some());
        app.handle_event(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(app.menu().is_none());
        assert_eq!(app.editor.text(), "draft prompt");
    }

    #[test]
    fn ctrl_c_goes_back_in_fullscreen_modes() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("prompt".into()))
            .unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        app.install_session(session);

        run_command(&mut app, "tree");
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.tree_view.is_none());

        run_command(&mut app, "branch");
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.branch_view.is_none());

        run_command(&mut app, "providers");
        app.provider_view.as_mut().unwrap().input = Some(String::new());
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.provider_view.is_none());

        run_command(&mut app, "resume");
        if let Some(view) = app.session_view.as_mut() {
            view.input = Some("name".into());
        }
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.session_view.is_none());

        run_command(&mut app, "mcp");
        app.mcp_view.as_mut().unwrap().add = Some(McpAddForm::default());
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.mcp_view.is_none());

        run_command(&mut app, "mcp");
        app.mcp_view.as_mut().unwrap().login = Some(McpLogin {
            server: "docs".into(),
            url: None,
            input: Some(String::new()),
        });
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.mcp_view.is_none());

        run_command(&mut app, "mcp");
        app.mcp_view.as_mut().unwrap().detail = true;
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.mcp_view.is_none());
    }

    #[test]
    fn ctrl_g_closes_modal_views() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("prompt".into()))
            .unwrap();

        let mut app = App::new("qw".into());
        app.install_session(session);
        run_command(&mut app, "tree");
        assert!(app.tree_view.is_some());
        app.handle_event(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(app.tree_view.is_none());

        run_command(&mut app, "branch");
        assert!(app.branch_view.is_some());
        app.handle_event(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(app.branch_view.is_none());

        run_command(&mut app, "providers");
        assert!(app.provider_view.is_some());
        app.handle_event(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(app.provider_view.is_none());
    }

    #[test]
    fn command_menu_restores_the_draft_after_the_model_picker_closes() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog(data.path(), "alpha", Some(128_000));
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        app.handle_event(Event::Paste("draft prompt".into()));
        run_command(&mut app, "models");
        assert_eq!(app.editor.text(), "/models ");
        assert!(app.menu().is_some_and(|menu| menu.kind == MenuKind::Models));

        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "draft prompt");
    }

    #[test]
    fn alt_x_command_menu_filters_and_executes_tree() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        app.handle_event(Event::Paste("tr".into()));
        let menu = app.menu().unwrap();
        assert_eq!(menu.items[0].label, "tree");
        assert_eq!(menu.selected_index(), 0);
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.editor.is_empty());
        assert!(app.menu().is_none());
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::System { name, params, body, .. })
                if name == "session" && params == "tree" && body.contains("No session entries")
        ));
    }

    fn tool_progress(index: usize, id: &str, arguments: &str) -> StreamUpdate {
        StreamUpdate::ToolCallProgress(providers::ToolCallProgress {
            index,
            id: id.into(),
            name: "bash".into(),
            arguments: arguments.into(),
        })
    }

    fn bash_item(id: &str, arguments: &str, result: &str, elapsed_ms: u64) -> ChatItem {
        ChatItem::ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: arguments.into(),
            result: result.into(),
            images: Vec::new(),
            is_error: false,
            timing: Timing::new(elapsed_ms, elapsed_ms),
        }
    }

    fn shared_update_app() -> (
        App,
        std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<StreamUpdate>>>,
    ) {
        let updates = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(QueueHarness {
                running: false,
                log: std::sync::Arc::default(),
                updates: std::sync::Arc::clone(&updates),
                pending: std::sync::Arc::default(),
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hi".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        (app, updates)
    }

    #[test]
    fn streamed_tool_arguments_render_partially_and_adopt_the_queued_call() {
        let (mut app, updates) = shared_update_app();
        updates.lock().unwrap().extend([
            StreamUpdate::Text("checking ".into()),
            tool_progress(0, "call_1", r#"{"command":"ec"#),
            tool_progress(0, "call_1", r#"{"command":"echo hi"}"#),
        ]);
        app.poll_harness();
        assert_eq!(app.status.state, SessionState::Working);
        assert_eq!(app.chat.len(), 3);
        assert!(matches!(
            &app.chat[2],
            ChatItem::ToolCallStream { index: 0, id, name, arguments }
                if id == "call_1" && name == "bash" && arguments == r#"{"command":"echo hi"}"#
        ));

        updates.lock().unwrap().extend([
            StreamUpdate::Item(ChatItem::Assistant("checking now".into())),
            StreamUpdate::ToolQueued(bash_item("call_1", r#"{"command":"echo hi"}"#, "", 0)),
            StreamUpdate::Usage(8),
            StreamUpdate::ToolStart(bash_item("call_1", r#"{"command":"echo hi"}"#, "", 0)),
            StreamUpdate::ToolComplete(bash_item("call_1", r#"{"command":"echo hi"}"#, "hi\n", 5)),
        ]);
        app.poll_harness();
        assert_eq!(app.chat.len(), 3);
        assert!(matches!(&app.chat[1], ChatItem::Assistant(text) if text == "checking now"));
        assert!(matches!(
            &app.chat[2],
            ChatItem::ToolCall { id, result, .. } if id == "call_1" && result == "hi\n"
        ));
        assert!(
            !app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::ToolCallStream { .. }))
        );
        assert!(
            !app.session
                .chat_items()
                .iter()
                .any(|item| matches!(item, ChatItem::ToolCallStream { .. }))
        );
    }

    fn wait_for_path(path: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        path.exists()
    }

    #[test]
    fn final_streamed_items_precede_tools_queued_while_streaming() {
        let (mut app, updates) = shared_update_app();
        updates.lock().unwrap().extend([
            StreamUpdate::Text("checking ".into()),
            tool_progress(0, "call_1", r#"{"command":"echo hi"}"#),
            StreamUpdate::ToolQueued(bash_item("call_1", r#"{"command":"echo hi"}"#, "", 0)),
            StreamUpdate::ToolStart(bash_item("call_1", r#"{"command":"echo hi"}"#, "", 0)),
            StreamUpdate::Item(ChatItem::Assistant("checking now".into())),
            StreamUpdate::Usage(8),
        ]);
        app.poll_harness();
        assert_eq!(app.chat.len(), 3);
        assert!(matches!(&app.chat[1], ChatItem::Assistant(text) if text == "checking now"));
        assert!(matches!(&app.chat[2], ChatItem::ToolCall { id, .. } if id == "call_1"));
        assert!(app.live_tools.contains_key("call_1"));
    }

    #[test]
    fn streamed_parallel_tools_dispatch_before_the_response_finishes() {
        use crate::test_http::{finish_sse, read_request, send_sse, start_sse};
        use serde_json::json;

        let directory = tempfile::tempdir().unwrap();
        let data = directory.path();
        let cwd = data.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server_cwd = cwd.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(read_request(&mut stream)["stream"], true);
            start_sse(&mut stream);
            send_sse(
                &mut stream,
                &json!({"type":"response.output_item.added","output_index":0,
                    "item":{"type":"function_call","call_id":"call_1","name":"bash","arguments":""}}),
            );
            send_sse(
                &mut stream,
                &json!({"type":"response.function_call_arguments.done","output_index":0,
                    "arguments":r#"{"command":"touch first_done","parallel":true}"#}),
            );
            // The response has not finished streaming: the completed call must
            // already run, before the next call's arguments even arrive.
            assert!(
                wait_for_path(&server_cwd.join("first_done"), Duration::from_secs(5)),
                "the completed call did not start while the response streamed"
            );
            send_sse(
                &mut stream,
                &json!({"type":"response.output_item.added","output_index":1,
                    "item":{"type":"function_call","call_id":"call_2","name":"bash","arguments":""}}),
            );
            send_sse(
                &mut stream,
                &json!({"type":"response.function_call_arguments.done","output_index":1,
                    "arguments":r#"{"command":"test -f first_done && touch second_done","parallel":true}"#}),
            );
            send_sse(
                &mut stream,
                &json!({"type":"response.completed","response":{
                    "output":[
                        {"type":"function_call","call_id":"call_1","name":"bash",
                            "arguments":r#"{"command":"touch first_done","parallel":true}"#},
                        {"type":"function_call","call_id":"call_2","name":"bash",
                            "arguments":r#"{"command":"test -f first_done && touch second_done","parallel":true}"#}
                    ],
                    "usage":{"input_tokens":10,"output_tokens":5}}}),
            );
            finish_sse(&mut stream);
            drop(stream);
            let (mut stream, _) = listener.accept().unwrap();
            let _request = read_request(&mut stream);
            start_sse(&mut stream);
            send_sse(
                &mut stream,
                &json!({"type":"response.done","response":{"output_text":"all done"}}),
            );
            finish_sse(&mut stream);
        });
        std::fs::write(
            data.join("auth.json"),
            r#"{"providers":{"openai-plan":{"api_key":"test","updated_at":0}}}"#,
        )
        .unwrap();
        let mut model = providers::all()
            .into_iter()
            .find(|p| p.id() == "openai-plan")
            .unwrap()
            .parse_models(
                r#"{"models":[{"slug":"gpt-test","context_window":272000}]}"#,
                "",
            )
            .unwrap()
            .remove(0);
        model.apis.insert("responses".into(), endpoint.clone());
        providers::save_cache(
            data,
            &providers::CachedCatalog {
                provider: "openai-plan".into(),
                endpoint,
                fetched_at: 1,
                models: vec![model],
            },
        )
        .unwrap();
        let mut app = App::with_harness(
            "test".into(),
            Box::new(crate::harness::LiveHarness::default()),
        );
        app.provider_data_dir = data.to_owned();
        app.config_dir = data.to_owned();
        let sessions = data.join("sessions");
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_model_change("openai-plan", "gpt-test")
            .unwrap();
        app.install_session(session);
        app.editor.set_text("run both");
        app.submit();
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.harness.is_running() {
            app.poll_harness();
            assert!(Instant::now() < deadline, "the run did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        app.poll_harness();
        server.join().unwrap();

        assert!(cwd.join("first_done").exists());
        assert!(cwd.join("second_done").exists());
        let tools = app
            .chat
            .iter()
            .filter_map(|item| match item {
                ChatItem::ToolCall {
                    id,
                    result,
                    is_error,
                    timing,
                    ..
                } => Some((id, result, *is_error, *timing)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), 2, "{:?}", app.chat);
        assert!(
            tools
                .iter()
                .all(|(_, _, is_error, timing)| !is_error && !timing.total.is_zero())
        );
    }

    #[test]
    fn tools_finishing_mid_stream_persist_after_the_response_items() {
        let (mut app, updates) = shared_update_app();
        updates.lock().unwrap().extend([
            StreamUpdate::Text("checking ".into()),
            tool_progress(0, "call_1", r#"{"command":"echo hi"}"#),
            StreamUpdate::ToolQueued(bash_item("call_1", r#"{"command":"echo hi"}"#, "", 0)),
            StreamUpdate::ToolStart(bash_item("call_1", r#"{"command":"echo hi"}"#, "", 0)),
            StreamUpdate::ToolComplete(bash_item("call_1", r#"{"command":"echo hi"}"#, "hi\n", 5)),
        ]);
        app.poll_harness();
        assert_eq!(app.chat.len(), 3);
        assert!(matches!(
            &app.chat[2],
            ChatItem::ToolCall { result, .. } if result == "hi\n"
        ));
        assert_eq!(
            app.session.chat_items(),
            [ChatItem::User("hi".into())],
            "the early tool result must wait for the streamed response items"
        );

        updates.lock().unwrap().extend([
            StreamUpdate::Item(ChatItem::Assistant("checking now".into())),
            StreamUpdate::Usage(8),
        ]);
        app.poll_harness();
        let items = app.session.chat_items();
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(matches!(&items[1], ChatItem::Assistant(text) if text == "checking now"));
        assert!(matches!(
            &items[2],
            ChatItem::ToolCall { id, result, .. } if id == "call_1" && result == "hi\n"
        ));
        assert!(app.pending_tool_saves.is_empty());
    }

    #[test]
    fn parallel_tool_results_resume_in_chat_order_even_with_reused_ids() {
        for interrupt in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut app, updates) = shared_update_app();
            app.install_session(SessionManager::new(dir.path(), Some(dir.path()), true));
            app.push_chat(ChatItem::User("run tools".into()));
            app.push_chat(bash_item("b", "{}", "previous round", 5));
            let first = bash_item("a", "{}", "", 0);
            let second = bash_item("b", "{}", "", 0);
            updates.lock().unwrap().extend([
                StreamUpdate::ToolQueued(first.clone()),
                StreamUpdate::ToolStart(first),
                StreamUpdate::ToolQueued(second.clone()),
                StreamUpdate::ToolStart(second),
                StreamUpdate::ToolComplete(bash_item("b", "{}", "second", 5)),
                StreamUpdate::Item(ChatItem::Assistant("checking".into())),
                StreamUpdate::Usage(8),
            ]);
            app.poll_harness();
            if interrupt {
                app.interrupt_run();
            } else {
                app.complete_live_tool(bash_item("a", "{}", "first", 10));
            }
            let saved =
                SessionManager::open(app.session.file().unwrap(), Some(dir.path())).unwrap();
            assert_eq!(saved.chat_items(), app.chat.to_vec());
        }
    }

    #[test]
    fn streamed_text_after_a_tool_preview_stays_before_it() {
        let (mut app, updates) = shared_update_app();
        updates.lock().unwrap().extend([
            tool_progress(0, "call_1", r#"{"command":"ec"#),
            StreamUpdate::Text("late ".into()),
        ]);
        app.poll_harness();
        assert_eq!(app.chat.len(), 3);
        assert!(matches!(&app.chat[1], ChatItem::Assistant(text) if text == "late "));
        assert!(matches!(
            &app.chat[2],
            ChatItem::ToolCallStream { id, .. } if id == "call_1"
        ));
    }

    #[test]
    fn a_dropped_call_discards_its_unadopted_preview() {
        let (mut app, updates) = shared_update_app();
        updates.lock().unwrap().extend([
            tool_progress(0, "call_1", r#"{"command":"a"}"#),
            tool_progress(1, "call_2", r#"{"command":"b"}"#),
            StreamUpdate::ToolQueued(bash_item("call_1", r#"{"command":"a"}"#, "", 0)),
            StreamUpdate::Usage(4),
        ]);
        app.poll_harness();
        assert_eq!(app.chat.len(), 2);
        assert!(matches!(
            &app.chat[1],
            ChatItem::ToolCall { id, .. } if id == "call_1"
        ));
        assert!(
            !app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::ToolCallStream { .. }))
        );
    }

    #[test]
    fn aborting_discards_in_flight_tool_arguments() {
        let (mut app, updates) = shared_update_app();
        updates.lock().unwrap().extend([
            StreamUpdate::Text("partial answer".into()),
            tool_progress(0, "call_1", r#"{"command":"ec"#),
        ]);
        app.poll_harness();
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.chat.len(), 3);
        assert!(matches!(
            &app.chat[1],
            ChatItem::Assistant(text) if text == "partial answer"
        ));
        assert!(matches!(
            &app.chat[2],
            ChatItem::Error { source, .. } if source == "aborted"
        ));
        assert!(
            !app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::ToolCallStream { .. }))
        );
    }

    #[test]
    fn a_provider_failure_discards_in_flight_tool_arguments() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([tool_progress(
                    0,
                    "call_1",
                    r#"{"command":"ec"#,
                )]),
                done: Some(vec![ChatItem::Error {
                    source: "provider".into(),
                    body: "boom".into(),
                    timing: Timing::new(0, 0),
                }]),
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hi".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.poll_harness();
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::Error { body, .. }) if body == "boom"
        ));
        assert!(
            !app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::ToolCallStream { .. }))
        );
    }

    #[test]
    fn retry_continues_from_partial_output_after_an_abort() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([
                    StreamUpdate::Thinking("plan".into()),
                    StreamUpdate::Text("partial answer".into()),
                ]),
                done: None,
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hello".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.poll_harness();
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));

        let harness = RetryHarness::new(false);
        let attempts = std::sync::Arc::clone(&harness.attempts);
        let histories = std::sync::Arc::clone(&harness.histories);
        app.harness = Box::new(harness);
        run_command(&mut app, "retry");

        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            app.chat
                .iter()
                .filter(|item| matches!(item, ChatItem::User(_)))
                .count(),
            1
        );
        let histories = histories.lock().unwrap();
        let history = &histories[0];
        assert!(
            history
                .iter()
                .any(|item| matches!(item, ChatItem::Assistant(text) if text == "partial answer"))
        );
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::Assistant(text)) if text == "reply 1"
        ));
    }

    #[test]
    fn retry_resends_a_failed_request_without_duplicating_the_user_turn() {
        let harness = RetryHarness::new(true);
        let attempts = std::sync::Arc::clone(&harness.attempts);
        let mut app = App::with_harness("qw".into(), Box::new(harness));
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hello".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::Error { source, .. }) if source.starts_with("provider")
        ));

        run_command(&mut app, "retry");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::Assistant(text)) if text == "reply 2"
        ));
        assert_eq!(
            app.chat
                .iter()
                .filter(|item| matches!(item, ChatItem::User(_)))
                .count(),
            1
        );
        assert!(app.chat.iter().any(|item| matches!(
            item,
            ChatItem::Error { source, .. } if source.starts_with("provider")
        )));
    }

    #[test]
    fn retry_does_nothing_after_a_successful_request() {
        let harness = RetryHarness::new(false);
        let attempts = std::sync::Arc::clone(&harness.attempts);
        let mut app = App::with_harness("qw".into(), Box::new(harness));
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hello".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);

        run_command(&mut app, "retry");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn retry_handles_an_aborted_request() {
        let harness = RetryHarness::new(false);
        let attempts = std::sync::Arc::clone(&harness.attempts);
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        session
            .append_message(ChatItem::User("aborted prompt".into()))
            .unwrap();
        let mut app = App::with_harness("qw".into(), Box::new(harness));
        app.install_session(session);

        run_command(&mut app, "retry");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::Assistant(text)) if text == "reply 1"
        ));
    }

    #[test]
    fn state_moves_from_working_to_done_and_advances_the_spinner() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(AsyncHarness {
                pending: Some(vec![ChatItem::Assistant("later".into())]),
                running: false,
            }),
        );
        assert_eq!(app.status.state, SessionState::New);
        app.handle_event(Event::Paste("hello".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.status.state, SessionState::Working);
        let frame = app.spinner_frame();
        app.advance_spinner();
        assert_ne!(app.spinner_frame(), frame);

        app.poll_harness();
        assert_eq!(app.status.state, SessionState::Done);
        assert!(
            app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::Assistant(text) if text == "later"))
        );
    }

    #[test]
    fn status_reflects_thinking_and_tool_states() {
        #[derive(Debug)]
        struct GatedHarness {
            updates: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<StreamUpdate>>>,
            running: bool,
        }

        impl Harness for GatedHarness {
            fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
                Vec::new()
            }

            fn submit_with_context(&mut self, _context: HarnessContext<'_>) -> Vec<ChatItem> {
                self.running = true;
                Vec::new()
            }

            fn poll_stream(&mut self) -> Option<StreamUpdate> {
                self.updates.lock().unwrap().pop_front()
            }

            fn cancel(&mut self) {
                self.running = false;
            }

            fn is_running(&self) -> bool {
                self.running
            }
        }

        let updates = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(GatedHarness {
                updates: std::sync::Arc::clone(&updates),
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hello".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.status.state, SessionState::Working);

        let push = |update| updates.lock().unwrap().push_back(update);

        push(StreamUpdate::Thinking("plan".into()));
        app.poll_harness();
        assert_eq!(app.status.state, SessionState::Thinking);
        assert_eq!(app.status.state.abbreviation(), "thnk");

        let tool = |result: &str| ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
            result: result.into(),
            is_error: false,
            timing: Timing::new(0, 0),
        };
        push(StreamUpdate::ToolQueued(tool("")));
        app.poll_harness();
        assert_eq!(app.status.state, SessionState::Tool);
        assert_eq!(app.status.state.abbreviation(), "tool");

        push(StreamUpdate::ToolStart(tool("")));
        app.poll_harness();
        assert_eq!(app.status.state, SessionState::Tool);

        push(StreamUpdate::ToolOutput {
            id: "call_1".into(),
            delta: "out".into(),
        });
        app.poll_harness();
        assert_eq!(app.status.state, SessionState::Tool);

        push(StreamUpdate::ToolComplete(tool("out")));
        app.poll_harness();
        assert_eq!(app.status.state, SessionState::Working);

        push(StreamUpdate::Text("answer".into()));
        app.poll_harness();
        assert_eq!(app.status.state, SessionState::Working);
    }

    #[test]
    fn resuming_a_compacted_turn_preserves_goal_state() {
        let mut app = goal_test_app();
        app.dispatch_prompt("unrelated turn");
        app.goal_last_turn_used_tools = true;
        app.set_goal("queued objective");
        app.harness.cancel();
        app.run_prompt("");
        assert!(app.goal_last_turn_used_tools);
        app.harness.cancel();
        app.poll_goal();
        assert!(app.harness.is_running());
        assert!(!app.goal_last_turn_used_tools);
        assert!(
            matches!(app.chat.last(), Some(ChatItem::Context(text)) if text.contains("queued objective"))
        );
    }

    #[test]
    fn failed_or_cancelled_compaction_recovers_pending_input() {
        for cancel in [true, false] {
            let mut app = App::new("qw".into());
            let (sender, receiver) = mpsc::channel();
            app.compaction = Some(receiver);
            app.resume_after_compaction = true;
            app.follow_up_queue.push_back("still pending".into());
            assert!(!app.start_compaction(true));
            assert!(app.resume_after_compaction);
            drop(sender);
            if cancel {
                app.cancel();
            } else {
                app.poll_compaction();
            }
            assert!(!app.resume_after_compaction);
            assert_eq!(app.editor.text(), "still pending");
            assert_eq!(app.queued_message_count(), 0);
        }
    }

    #[test]
    fn empty_alt_x_draft_survives_tab_and_blocks_unmatched_submission() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        app.handle_event(Event::Paste("name".into()));
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_event(Event::Paste("not a command".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.chat.is_empty());
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.editor.is_empty());
        assert!(app.tree_view.is_none());
    }

    #[test]
    fn compaction_result_updates_the_session_and_state() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut app = App::new("qw".into());
        app.install_session(populated_session(&cwd, &sessions));
        let model = ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test Model".into(),
            context_window: Some(1_000_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        };
        app.apply_model(model.clone());
        let preparation = app.session.prepare_compaction(1).unwrap();
        let (sender, receiver) = mpsc::channel();
        sender
            .send(CompactionRun {
                outcome: Ok(CompactionOutcome {
                    summary: "checkpoint summary".into(),
                    usage: crate::providers::Usage::default(),
                    details: crate::compaction::CompactionDetails::default(),
                }),
                preparation,
                model,
                system_prompt: "system prompt".into(),
            })
            .unwrap();
        app.status.state = SessionState::Compacting;
        app.compaction = Some(receiver);
        app.poll_compaction();

        let model = app.current_model().unwrap();
        let expected = crate::harness::history_messages(&app.session.context_items(), model);
        assert!(
            expected[0]
                .content
                .contains("<summary>\ncheckpoint summary")
        );
        assert_eq!(crate::harness::history_messages(&app.chat, model), expected);
        let reopened = SessionManager::open(app.session.file().unwrap(), Some(&sessions)).unwrap();
        assert_eq!(
            crate::harness::history_messages(&reopened.chat_items_with_context(), model),
            expected
        );
        assert_eq!(app.status.state, SessionState::Done);
        assert!(app.session.chat_items().iter().any(|item| {
            matches!(item, ChatItem::System { name, body, .. } if name == "compaction" && body == "checkpoint summary")
        }));
        assert!(
            app.chat.iter().any(|item| {
                matches!(item, ChatItem::System { name, .. } if name == "compaction")
            })
        );
    }

    #[test]
    fn cache_misses_are_detected_and_persisted() {
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.current_model = Some(ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test".into(),
            context_window: Some(1_000_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 2.0,
            output_cost: 6.0,
            cache_read_cost: 0.2,
            cache_write_cost: 0.0,
            thinking_levels: vec!["off".into(), "high".into()],
            default_thinking_level: "high".into(),
            apis: std::collections::BTreeMap::new(),
        });

        app.apply_metrics(RunMetrics {
            input_tokens: 0,
            output_tokens: 10,
            cache_read_tokens: 2_000,
            cache_write_tokens: 0,
            context_tokens: 2_010,
            context_estimated: false,
            context_prompt_tokens: 2_000,
            context_cache_read_tokens: 2_000,
            context_cache_write_tokens: 0,
            elapsed: std::time::Duration::from_secs(1),
            cost_usd: 0.001,
        });
        assert_eq!(app.status.cache_hit_rate, Some(100.0));

        app.apply_metrics(RunMetrics {
            input_tokens: 2_000,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            context_tokens: 2_010,
            context_estimated: false,
            context_prompt_tokens: 2_000,
            context_cache_read_tokens: 0,
            context_cache_write_tokens: 0,
            elapsed: std::time::Duration::from_secs(1),
            cost_usd: 0.004,
        });
        assert_eq!(app.status.cache_missed_tokens, 2_000);
        assert!((app.status.cache_missed_cost - 0.0036).abs() < 1e-9);
        assert_eq!(app.session.usage_totals().missed_tokens, 2_000);
        assert_eq!(app.session.usage_totals().cache_read_tokens, 2_000);
        assert!(
            app.chat
                .iter()
                .any(|item| { matches!(item, ChatItem::System { name, .. } if name == "cache") })
        );
    }

    #[test]
    fn cache_misses_ignore_earlier_tool_rounds() {
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.current_model = Some(ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test".into(),
            context_window: Some(1_000_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 2.0,
            output_cost: 6.0,
            cache_read_cost: 0.2,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        });

        // A tool-heavy run: three requests summed, only the last one is the
        // context that the next run can reuse.
        app.apply_metrics(RunMetrics {
            input_tokens: 30_000,
            output_tokens: 900,
            cache_read_tokens: 270_000,
            cache_write_tokens: 0,
            context_tokens: 100_400,
            context_estimated: false,
            context_prompt_tokens: 100_000,
            context_cache_read_tokens: 90_000,
            context_cache_write_tokens: 0,
            elapsed: std::time::Duration::from_secs(1),
            cost_usd: 0.001,
        });
        assert_eq!(app.status.cache_missed_tokens, 0);

        // The next single-request run reuses the previous final prompt almost
        // entirely; the aggregate baseline must not report the old rounds as a
        // miss.
        app.apply_metrics(RunMetrics {
            input_tokens: 2_000,
            output_tokens: 100,
            cache_read_tokens: 100_000,
            cache_write_tokens: 0,
            context_tokens: 102_100,
            context_estimated: false,
            context_prompt_tokens: 102_000,
            context_cache_read_tokens: 100_000,
            context_cache_write_tokens: 0,
            elapsed: std::time::Duration::from_secs(1),
            cost_usd: 0.001,
        });
        assert_eq!(app.status.cache_missed_tokens, 0);
        assert_eq!(app.status.cache_missed_cost, 0.0);
        assert!(
            !app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::System { name, .. } if name == "cache"))
        );
    }

    #[test]
    fn usage_updates_tps_context_cost_and_persists() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(MetricsHarness {
                metrics: Some(RunMetrics {
                    input_tokens: 100,
                    output_tokens: 50,
                    cache_read_tokens: 20,
                    cache_write_tokens: 10,
                    context_tokens: 180,
                    context_estimated: false,
                    context_prompt_tokens: 130,
                    context_cache_read_tokens: 20,
                    context_cache_write_tokens: 10,
                    elapsed: std::time::Duration::from_secs(2),
                    cost_usd: 0.0123,
                }),
            }),
        );
        app.install_session(SessionManager::new(&cwd, Some(&sessions), true));
        app.current_model = Some(ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test Model".into(),
            context_window: Some(1_000_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        });

        app.handle_event(Event::Paste("measure me".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!((app.status.tokens_per_second - 50.0 / 0.15).abs() < 0.001);
        assert_eq!(app.status.context_used, 180);
        assert_eq!(app.status.context_limit, 1_000_000);
        assert!((app.status.cost_usd - 0.0123).abs() < 1e-9);
        assert!((app.session.total_cost() - 0.0123).abs() < 1e-9);
        assert_eq!(app.session.context_tokens(), 180);

        let path = app.session.file().unwrap().to_owned();
        let mut resumed = App::new("qw".into());
        resumed.install_session(SessionManager::open(&path, Some(&sessions)).unwrap());
        assert!((resumed.status.cost_usd - 0.0123).abs() < 1e-9);
        assert_eq!(resumed.status.context_used, 180);
    }

    #[test]
    fn gpt_context_updates_during_tools_and_estimates_missing_final_usage() {
        use crate::test_http::{read_request, respond_sse};
        use serde_json::json;

        let directory = tempfile::tempdir().unwrap();
        let data = directory.path();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        // Hold the final response so we can check the live per-round count.
        let (release, wait) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(read_request(&mut stream)["stream"], true);
            respond_sse(
                &mut stream,
                &[json!({"type":"response.completed","response":{
                    "usage":{"input_tokens":130000,"input_tokens_details":{"cached_tokens":120000},"output_tokens":6000},
                    "output":[{"type":"function_call","call_id":"run","name":"bash","arguments":r#"{"command":"printf hello"}"#}]
                }})],
            );
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            respond_sse(
                &mut stream,
                &[json!({"type":"response.done","response":{"output_text":"done"}})],
            );
        });
        std::fs::write(
            data.join("auth.json"),
            r#"{"providers":{"openai-plan":{"api_key":"test","updated_at":0}}}"#,
        )
        .unwrap();
        let mut model = providers::all()
            .into_iter()
            .find(|p| p.id() == "openai-plan")
            .unwrap()
            .parse_models(
                r#"{"models":[{"slug":"gpt-test","context_window":272000}]}"#,
                "",
            )
            .unwrap()
            .remove(0);
        model.apis.insert("responses".into(), endpoint.clone());
        providers::save_cache(
            data,
            &providers::CachedCatalog {
                provider: "openai-plan".into(),
                endpoint,
                fetched_at: 1,
                models: vec![model],
            },
        )
        .unwrap();
        let mut app = App::with_harness(
            "test".into(),
            Box::new(crate::harness::LiveHarness::default()),
        );
        app.provider_data_dir = data.to_owned();
        app.config_dir = data.to_owned();
        let mut session = SessionManager::new(data, Some(data), true);
        session
            .append_model_change("openai-plan", "gpt-test")
            .unwrap();
        app.install_session(session);
        app.editor.set_text("inspect");
        app.submit();
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.status.context_used == 0 && app.harness.is_running() {
            app.poll_harness();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.status.context_percent(), 50.0);
        assert!(!app.status.context_estimated);
        assert!(app.harness.is_running());
        release.send(()).unwrap();
        while app.harness.is_running() {
            app.poll_harness();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        server.join().unwrap();
        let estimate = app.status.context_used;
        assert!(estimate > 0 && estimate < 136_000);
        assert!(app.status.context_estimated);
        assert_eq!(app.status.input_tokens, 10_000);
        assert_eq!(app.status.cache_read_tokens, 120_000);
        assert_eq!(app.status.output_tokens, 6_000);
        assert_eq!(app.status.cache_hit_rate, None);
        let reopened = SessionManager::open(app.session.file().unwrap(), Some(data)).unwrap();
        assert_eq!(reopened.context_usage(), (estimate, true));
        assert_eq!(reopened.cache_baseline(), None);
        assert_eq!(reopened.cache_hit_rate(), None);
    }

    #[test]
    fn context_usage_tracks_one_request_not_the_run_total() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(MetricsHarness {
                metrics: Some(RunMetrics {
                    input_tokens: 90_000,
                    output_tokens: 30_000,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    context_tokens: 30_000,
                    context_estimated: false,
                    context_prompt_tokens: 30_000,
                    context_cache_read_tokens: 0,
                    context_cache_write_tokens: 0,
                    elapsed: std::time::Duration::from_secs(1),
                    cost_usd: 0.0,
                }),
            }),
        );
        app.install_session(SessionManager::new(&cwd, Some(&sessions), true));
        app.current_model = Some(ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test Model".into(),
            context_window: Some(100_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
        });

        app.handle_event(Event::Paste("many tool rounds".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.status.context_used, 30_000);
        assert_eq!(app.session.context_tokens(), 30_000);
        assert!(app.compaction.is_none());

        let path = app.session.file().unwrap().to_owned();
        let mut resumed = App::new("qw".into());
        resumed.install_session(SessionManager::open(&path, Some(&sessions)).unwrap());
        assert_eq!(resumed.status.context_used, 30_000);
    }

    #[test]
    fn chat_is_persisted_and_restored_by_a_new_session() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut app = App::new("qw".into());
        app.session = SessionManager::new(&cwd, Some(&sessions), true);

        app.handle_event(Event::Paste("persist me".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let path = app.session.file().unwrap().to_owned();
        assert!(path.exists());

        let mut resumed = App::new("qw".into());
        resumed.install_session(SessionManager::open(&path, Some(&sessions)).unwrap());
        assert!(
            resumed
                .chat
                .iter()
                .any(|item| { matches!(item, ChatItem::User(text) if text == "persist me") })
        );
        assert!(resumed.chat.iter().any(|item| {
            matches!(item, ChatItem::Assistant(text) if text.contains("dummy response"))
        }));
    }

    fn populated_session(cwd: &Path, sessions: &Path) -> SessionManager {
        let mut session = SessionManager::new(cwd, Some(sessions), true);
        session
            .append_message(ChatItem::User("one".into()))
            .unwrap();
        session
            .append_message(ChatItem::Assistant("first reply".into()))
            .unwrap();
        session
            .append_message(ChatItem::User("two".into()))
            .unwrap();
        session
            .append_message(ChatItem::Assistant("second reply".into()))
            .unwrap();
        session
    }

    #[test]
    fn branch_and_export_commands_work() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let data = directory.path().join("data");

        let mut app = App::new("qw".into());
        app.provider_data_dir = data.clone();
        app.config_dir = data.clone();
        app.install_session(populated_session(&cwd, &sessions));
        run_command(&mut app, "branch");
        assert!(app.branch_view.is_some());
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.branch_view.is_none());
        assert!(
            app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "one"))
        );
        assert!(
            !app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "two"))
        );

        run_command(&mut app, "export");
        let exports = std::fs::read_dir(data.join("exports")).unwrap().count();
        assert_eq!(exports, 1);
    }

    #[test]
    fn picker_protects_active_session_opened_by_an_alternate_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let mut saved = SessionManager::new(dir.path(), Some(&store), true);
        saved
            .append_message(ChatItem::User("keep me".into()))
            .unwrap();
        let file = saved.file().unwrap();
        let alias = store.join("../store").join(file.file_name().unwrap());
        let mut app = App::new("qw".into());
        app.provider_data_dir = dir.path().to_owned();
        app.install_session(SessionManager::open(&alias, Some(&store)).unwrap());
        app.open_session_picker(false);
        for action in ['e', 'd'] {
            app.handle_event(key(KeyCode::Char(action), KeyModifiers::NONE));
            let view = app.session_view.as_ref().unwrap();
            assert!(view.message.as_deref().unwrap().contains("active session"));
            assert!(view.input.is_none());
            assert!(file.exists());
        }
    }

    #[test]
    fn session_picker_renames_and_archives_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut alpha = SessionManager::new(&cwd, Some(&sessions), true);
        alpha
            .append_message(ChatItem::User("alpha".into()))
            .unwrap();
        alpha.set_name("Alpha").unwrap();
        let mut beta = SessionManager::new(&cwd, Some(&sessions), true);
        beta.append_message(ChatItem::User("beta".into())).unwrap();
        beta.set_name("Beta").unwrap();

        let data = directory.path().join("data");
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.clone();
        app.config_dir = data.clone();
        app.session = SessionManager::new(&cwd, Some(&sessions), true);
        app.open_session_picker(false);
        assert_eq!(app.session_view.as_ref().unwrap().sessions.len(), 2);

        app.handle_event(key(KeyCode::Char('e'), KeyModifiers::NONE));
        assert!(app.session_view.as_ref().unwrap().input.is_some());
        app.session_view.as_mut().unwrap().input = Some("Renamed".into());
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.session_view
                .as_ref()
                .unwrap()
                .sessions
                .iter()
                .any(|session| session.name.as_deref() == Some("Renamed"))
        );

        app.handle_event(key(KeyCode::Char('d'), KeyModifiers::NONE));
        assert_eq!(app.session_view.as_ref().unwrap().sessions.len(), 1);
        assert!(
            app.session_view
                .as_ref()
                .unwrap()
                .message
                .as_deref()
                .unwrap()
                .contains("archived")
        );
        let archives = data.join("archive");
        assert!(walks(&archives));

        app.handle_event(key(KeyCode::Char('a'), KeyModifiers::NONE));
        let view = app.session_view.as_ref().unwrap();
        assert!(view.show_archived);
        assert_eq!(view.sessions.len(), 2);
        let archived = view
            .sessions
            .iter()
            .position(|session| session.archived)
            .unwrap();
        app.session_view.as_mut().unwrap().selected = archived;
        app.handle_event(key(KeyCode::Char('d'), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(walks(&archives));
        assert_eq!(app.session_view.as_ref().unwrap().sessions.len(), 2);
        app.handle_event(key(KeyCode::Char('d'), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(app.session_view.as_ref().unwrap().sessions.len(), 1);
        assert!(!walks(&archives));
        assert!(
            app.session_view
                .as_ref()
                .unwrap()
                .message
                .as_deref()
                .unwrap()
                .contains("permanently deleted")
        );
    }

    #[test]
    fn private_workspaces_are_per_session_and_archive_with_the_session() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("data");
        let store = directory.path().join("store");
        let root = crate::session::private_workspace_root(&data);
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.clone();
        app.config_dir = data.clone();

        let mut archived = SessionManager::start(&root, Some(&store), true, &data).unwrap();
        let archived_workspace = archived.cwd().to_owned();
        assert!(crate::session::is_private_workspace(
            &archived_workspace,
            &data
        ));
        archived
            .append_message(ChatItem::User("archived".into()))
            .unwrap();
        std::fs::write(archived_workspace.join("notes.txt"), "kept").unwrap();
        let mut active =
            SessionManager::start(&archived_workspace, Some(&store), true, &data).unwrap();
        let active_workspace = active.cwd().to_owned();
        assert_ne!(active_workspace, archived_workspace);
        active
            .append_message(ChatItem::User("active".into()))
            .unwrap();
        app.install_session(active);

        // A new session works in a workspace of its own.
        app.start_new_session();
        let fresh_workspace = app.session.cwd().to_owned();
        assert!(crate::session::is_private_workspace(
            &fresh_workspace,
            &data
        ));
        assert!(fresh_workspace != archived_workspace && fresh_workspace != active_workspace);
        // An empty session hands its workspace back when it is replaced.
        app.start_new_session();
        assert!(!fresh_workspace.exists());

        app.session = SessionManager::start(&root, Some(&store), true, &data).unwrap();
        app.session
            .append_message(ChatItem::User("picker".into()))
            .unwrap();
        std::fs::write(app.session.cwd().join("picker.txt"), "kept").unwrap();
        app.open_session_picker(false);
        let picker_workspace = app.session.cwd().to_owned();
        let view = app.session_view.as_mut().unwrap();
        assert_eq!(view.sessions.len(), 3);
        let selected = view
            .sessions
            .iter()
            .position(|info| Path::new(&info.cwd) == archived_workspace)
            .unwrap();
        view.selected = selected;

        app.handle_event(key(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(
            !archived_workspace.exists(),
            "archiving moves the workspace"
        );
        assert_eq!(app.session_view.as_ref().unwrap().sessions.len(), 2);

        app.handle_event(key(KeyCode::Char('a'), KeyModifiers::NONE));
        let restored = {
            let view = app.session_view.as_mut().unwrap();
            assert_eq!(view.sessions.len(), 3);
            let selected = view
                .sessions
                .iter()
                .position(|info| info.archived && Path::new(&info.cwd) == archived_workspace)
                .unwrap();
            view.selected = selected;
            view.sessions[selected].clone()
        };
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.session.cwd(), archived_workspace);
        assert_eq!(
            std::fs::read_to_string(archived_workspace.join("notes.txt")).unwrap(),
            "kept"
        );
        assert!(restored.archived);
        assert!(
            picker_workspace.is_dir(),
            "the previous session keeps its workspace"
        );
    }

    fn walks(path: &Path) -> bool {
        std::fs::read_dir(path)
            .map(|entries| {
                entries.flatten().any(|entry| {
                    entry.path().is_dir() && walks(&entry.path())
                        || entry.path().extension().is_some_and(|ext| ext == "gz")
                })
            })
            .unwrap_or(false)
    }

    #[test]
    fn session_picker_loads_a_saved_session_and_name_works() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut saved = SessionManager::new(&cwd, Some(&sessions), true);
        saved
            .append_message(ChatItem::User("saved prompt".into()))
            .unwrap();
        saved.set_name("saved session").unwrap();

        let mut app = App::new("qw".into());
        app.session = SessionManager::new(&cwd, Some(&sessions), true);
        app.open_session_picker(false);
        let view = app.session_view.as_ref().unwrap();
        assert_eq!(view.sessions.len(), 1);
        assert_eq!(view.sessions[0].name.as_deref(), Some("saved session"));

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.session_view.is_none());
        assert!(
            app.chat
                .iter()
                .any(|item| { matches!(item, ChatItem::User(text) if text == "saved prompt") })
        );

        run_command(&mut app, "name renamed");
        assert_eq!(app.session.name().as_deref(), Some("renamed"));
    }

    #[test]
    fn ctrl_c_closes_session_picker_even_while_renaming() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::new(
            directory.path(),
            Some(directory.path()),
            true,
        ));
        app.open_session_picker(false);
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.session_view.is_none());
        assert!(!app.should_quit());

        app.open_session_picker(false);
        app.session_view.as_mut().unwrap().input = Some("rename".into());
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.session_view.is_none());
        assert!(!app.should_quit());
    }

    #[test]
    fn models_command_selects_and_sets_the_default() {
        let data = tempfile::tempdir().unwrap();
        providers::save_cache(
            data.path(),
            &providers::CachedCatalog {
                provider: "opencode-go".into(),
                endpoint: "https://opencode.ai/inference/go/v1/models".into(),
                fetched_at: 1,
                models: vec![
                    providers::ModelEndpoint {
                        input: Vec::new(),
                        id: "alpha".into(),
                        name: "Alpha Model".into(),
                        apis: std::collections::BTreeMap::new(),
                        context_window: Some(128_000),
                        max_context_window: None,
                        max_tokens: None,
                        input_cost: 0.0,
                        output_cost: 0.0,
                        cache_read_cost: 0.0,
                        cache_write_cost: 0.0,
                        thinking_levels: Vec::new(),
                        default_thinking_level: String::new(),
                    },
                    providers::ModelEndpoint {
                        input: Vec::new(),
                        id: "beta".into(),
                        name: "Beta Model".into(),
                        apis: std::collections::BTreeMap::new(),
                        context_window: Some(256_000),
                        max_context_window: None,
                        max_tokens: None,
                        input_cost: 0.0,
                        output_cost: 0.0,
                        cache_read_cost: 0.0,
                        cache_write_cost: 0.0,
                        thinking_levels: Vec::new(),
                        default_thinking_level: String::new(),
                    },
                ],
            },
        )
        .unwrap();
        providers::login(data.path(), "opencode-go", "test-key").unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();

        run_command(&mut app, "models");
        assert_eq!(app.editor.text(), "/models ");
        app.sync_menu();
        assert_eq!(app.menu().unwrap().kind, MenuKind::Models);

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current_model().unwrap().id, "alpha");
        assert_eq!(app.status.model, "Alpha Model");
        assert_eq!(app.status.context_limit, 128_000);
        assert!(app.editor.is_empty());

        run_command(&mut app, "models");
        app.handle_event(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(
            providers::default_model(data.path()),
            Some(providers::DefaultModel {
                provider: "opencode-go".into(),
                id: "alpha".into(),
            })
        );
        assert!(app.editor.is_empty());
        assert!(app.menu().is_none());
    }

    #[test]
    fn failing_to_save_default_does_not_change_model_or_close_picker() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog(data.path(), "alpha", Some(128_000));
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        // A directory in place of the settings file cannot be read or replaced.
        std::fs::create_dir(data.path().join("provider-settings.json")).unwrap();
        run_command(&mut app, "models");
        app.handle_event(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.default_model_reference().is_none());
        assert!(app.current_model().is_none());
        assert!(app.model_picker_open);
        assert!(app.menu().is_some());
    }

    #[test]
    fn switching_to_a_model_without_context_metadata_clears_the_old_limit() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog(data.path(), "alpha", Some(128_000));
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        app.set_configured_model("opencode-go", "alpha");
        assert_eq!(app.status.context_limit, 128_000);
        let mut model = app.current_model().unwrap().clone();
        model.id = "beta".into();
        model.context_window = None;
        app.apply_model(model);
        assert_eq!(app.status.context_limit, 0);
    }

    #[test]
    fn recovering_queued_text_closes_the_model_picker_and_restores_the_draft() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog(data.path(), "alpha", Some(128_000));
        let pending = std::sync::Arc::new(std::sync::Mutex::new(vec![(
            QueueKind::Steer,
            "queued".to_owned(),
        )]));
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(QueueHarness {
                pending,
                ..QueueHarness::default()
            }),
        );
        app.steer_queue.push_back("queued".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        app.editor.set_text("draft");
        run_command(&mut app, "models");
        app.handle_event(key(KeyCode::Up, KeyModifiers::ALT));

        assert!(!app.model_picker_open);
        assert_eq!(app.editor.text(), "queued\ndraft");
        assert_eq!(app.queued_message_count(), 0);
    }

    #[test]
    fn dismissing_the_model_picker_without_matches_restores_the_draft() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog(data.path(), "alpha", Some(128_000));
        for cancel in [
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Char('g'), KeyModifiers::CONTROL),
        ] {
            let mut app = App::new("qw".into());
            app.provider_data_dir = data.path().to_owned();
            app.config_dir = data.path().to_owned();
            app.editor.set_text("draft prompt");
            run_command(&mut app, "models");
            app.handle_event(Event::Paste("no match".into()));
            assert!(app.menu().is_none());
            app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
            assert_eq!(app.editor.text(), "/models no match");
            app.handle_event(cancel);
            assert_eq!(app.editor.text(), "draft prompt");
            assert!(app.tree_view.is_none());
        }
    }

    #[test]
    fn no_session_mode_cannot_open_the_saved_session_picker() {
        let mut app = App::new("qw".into());
        app.open_session_picker(false);
        assert!(app.session_view.is_none());
        assert!(
            matches!(app.chat.last(), Some(ChatItem::System { body, .. }) if body.contains("--no-session"))
        );
    }

    #[test]
    fn model_picker_filters_immediately_while_typing() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog_with_models(
            data.path(),
            &[("alpha", "Alpha Model"), ("beta", "Beta Model")],
            Some(128_000),
        );
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        run_command(&mut app, "models");
        assert_eq!(app.menu().unwrap().items.len(), 2);

        app.handle_event(Event::Paste("be".into()));
        assert_eq!(app.editor.text(), "/models be");
        assert_eq!(app.menu().unwrap().items.len(), 1);
        assert_eq!(app.menu().unwrap().items[0].label, "Beta Model");

        app.handle_event(Event::Paste("ta nomatch".into()));
        assert!(app.menu().is_none());
        app.handle_event(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert!(app.menu().is_none());
        for _ in 0..8 {
            app.handle_event(key(KeyCode::Backspace, KeyModifiers::NONE));
        }
        assert_eq!(app.menu().unwrap().items.len(), 1);
        assert_eq!(app.menu().unwrap().items[0].label, "Beta Model");
    }

    #[test]
    fn model_visibility_shortcuts_hide_reveal_and_restore_one_model() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog(data.path(), "alpha", Some(128_000));
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        run_command(&mut app, "models");
        app.sync_menu();
        assert_eq!(app.menu().unwrap().items.len(), 1);

        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::CONTROL));
        assert!(app.menu().is_none());
        assert!(providers::visible_models(data.path()).is_empty());
        assert_eq!(providers::models(data.path()).len(), 1);

        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::ALT));
        let menu = app.menu().unwrap();
        assert_eq!(menu.items.len(), 1);
        assert!(menu.items[0].label.starts_with("! "));
        assert!(menu.items[0].description.contains("hidden"));

        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::CONTROL));
        assert_eq!(providers::visible_models(data.path()).len(), 1);
        assert!(!app.menu().unwrap().items[0].label.starts_with("! "));
    }

    #[test]
    fn ctrl_h_unhides_a_model_inside_a_hidden_provider() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog_with_models(
            data.path(),
            &[("alpha", "Alpha Model"), ("beta", "Beta Model")],
            Some(128_000),
        );
        providers::set_provider_hidden(data.path(), "opencode-go", true).unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        run_command(&mut app, "models");
        assert!(app.show_hidden_models);
        assert_eq!(app.menu().unwrap().items.len(), 2);

        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::CONTROL));
        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::ALT));
        let menu = app.menu().unwrap();
        assert_eq!(menu.items.len(), 1);
        assert_eq!(menu.items[0].label, "Beta Model");

        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::CONTROL));
        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::ALT));
        let menu = app.menu().unwrap();
        assert_eq!(menu.items.len(), 2);
        assert!(menu.items.iter().any(|item| item.label.starts_with("! ")));
    }

    #[test]
    fn hiding_a_model_keeps_the_picker_selection_index() {
        let data = tempfile::tempdir().unwrap();
        app_provider_catalog_with_models(
            data.path(),
            &[
                ("alpha", "Alpha Model"),
                ("beta", "Beta Model"),
                ("gamma", "Gamma Model"),
            ],
            Some(128_000),
        );
        let mut app = App::new("qw".into());
        app.provider_data_dir = data.path().to_owned();
        app.config_dir = data.path().to_owned();
        run_command(&mut app, "models");
        assert_eq!(app.menu().unwrap().items.len(), 3);

        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.menu().unwrap().selected_index(), 1);
        assert_eq!(app.menu().unwrap().items[1].label, "Beta Model");

        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::CONTROL));
        let menu = app.menu().unwrap();
        assert_eq!(menu.items.len(), 2);
        assert_eq!(menu.selected_index(), 1);
        assert_eq!(menu.items[menu.selected_index()].label, "Gamma Model");

        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::ALT));
        let menu = app.menu().unwrap();
        assert_eq!(menu.items.len(), 3);
        assert_eq!(menu.selected_index(), 1);
        assert!(menu.items[1].label.starts_with("! "));
    }

    #[test]
    fn providers_command_logs_in_and_out_with_stored_auth() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        run_command(&mut app, "providers");
        assert!(app.provider_view.is_some());
        let selected = app
            .provider_view
            .as_ref()
            .unwrap()
            .statuses
            .iter()
            .position(|provider| provider.id == "opencode-go")
            .unwrap();
        app.provider_view.as_mut().unwrap().selected = selected;

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.provider_view.as_ref().unwrap().input.as_deref(),
            Some("")
        );
        app.handle_event(Event::Paste("oc_test_key".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));

        let view = app.provider_view.as_ref().unwrap();
        assert!(view.input.is_none());
        assert!(view.statuses[0].logged_in);
        assert!(view.message.as_deref().unwrap().contains("Logged in"));
        assert!(directory.path().join("auth.json").exists());

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let view = app.provider_view.as_ref().unwrap();
        assert!(view.input.is_none());
        assert!(
            view.message
                .as_deref()
                .unwrap()
                .contains("Press l to log out")
        );

        app.handle_event(key(KeyCode::Char('l'), KeyModifiers::NONE));
        let view = app.provider_view.as_ref().unwrap();
        assert!(!view.statuses[0].logged_in);
        assert!(view.message.as_deref().unwrap().contains("Logged out"));
    }

    #[test]
    fn mcp_menu_adds_a_stdio_server() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        app.install_session(SessionManager::in_memory(directory.path()));
        run_command(&mut app, "mcp");
        assert!(app.mcp_view.as_ref().unwrap().snapshot.servers.is_empty());

        app.handle_event(key(KeyCode::Char('a'), KeyModifiers::NONE));
        let form = app.mcp_view.as_ref().unwrap().add.as_ref().unwrap();
        assert_eq!(form.selected_field(), McpAddField::Name);
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.mcp_view
                .as_ref()
                .unwrap()
                .add
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("name")
        );

        app.handle_event(Event::Paste("demo".into()));
        for _ in 0..3 {
            app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        }
        app.handle_event(Event::Paste("true".into()));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(Event::Paste("-y server".into()));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(Event::Paste("TOKEN=secret, OTHER=\"two words\"".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));

        let view = app.mcp_view.as_ref().unwrap();
        assert!(view.add.is_none());
        assert!(view.message.as_deref().unwrap().contains("Added demo"));
        assert!(
            view.snapshot
                .servers
                .iter()
                .any(|server| server.name == "demo")
        );
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(directory.path().join("mcp.json")).unwrap(),
        )
        .unwrap();
        let entry = &saved["mcpServers"]["demo"];
        assert_eq!(entry["command"], "true");
        assert_eq!(entry["args"][1], "server");
        assert_eq!(entry["env"]["TOKEN"], "secret");
        assert_eq!(entry["env"]["OTHER"], "two words");
        assert_eq!(entry["exposure"], "direct");
    }

    #[test]
    fn mcp_add_form_supports_http_toggle_and_project_scope() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        app.install_session(SessionManager::in_memory(directory.path()));
        run_command(&mut app, "mcp");
        app.handle_event(key(KeyCode::Char('a'), KeyModifiers::NONE));
        app.handle_event(Event::Paste("remote".into()));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            app.mcp_view
                .as_ref()
                .unwrap()
                .add
                .as_ref()
                .unwrap()
                .transport,
            McpAddTransport::Http
        );
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            app.mcp_view.as_ref().unwrap().add.as_ref().unwrap().field,
            2
        );
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(Event::Paste("https://example.com/mcp".into()));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(Event::Paste("Authorization=Bearer secret".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let view = app.mcp_view.as_ref().unwrap();
        assert!(view.add.is_none());
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(directory.path().join(".qw/mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved["mcpServers"]["remote"]["url"],
            "https://example.com/mcp"
        );
        assert_eq!(
            saved["mcpServers"]["remote"]["headers"]["Authorization"],
            "Bearer secret"
        );
    }

    #[test]
    fn submit_attaches_image_file_mentions() {
        let directory = tempfile::tempdir().unwrap();
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            2,
            image::Rgba([255, 0, 0, 255]),
        ));
        let mut tiny_png = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut tiny_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        std::fs::write(directory.path().join("shot.png"), tiny_png).unwrap();
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.handle_event(Event::Paste("@shot.png what is this?".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let first = &app.chat[0];
        let ChatItem::UserWithImages { text, images } = first else {
            panic!("expected image attachment, got {first:?}");
        };
        assert!(text.contains("@shot.png"));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert!(!images[0].data.is_empty());
    }

    #[test]
    fn mcp_login_input_pastes_submits_and_cancels() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        app.install_session(SessionManager::in_memory(directory.path()));
        run_command(&mut app, "mcp");

        let control = Arc::new(Mutex::new(mcp::oauth::SignInControl::default()));
        let (sender, receiver) = mpsc::channel();
        app.mcp_signin = Some(McpSignInJob {
            server: "docs".into(),
            control: Arc::clone(&control),
            receiver,
        });
        app.mcp_view.as_mut().unwrap().login = Some(McpLogin {
            server: "docs".into(),
            url: Some("http://auth.example/authorize".into()),
            input: Some(String::new()),
        });
        app.handle_event(Event::Paste(
            "http://127.0.0.1:9999/callback?code=abc&state=s1".into(),
        ));
        assert_eq!(
            app.mcp_view
                .as_ref()
                .unwrap()
                .login
                .as_ref()
                .unwrap()
                .input
                .as_deref(),
            Some("http://127.0.0.1:9999/callback?code=abc&state=s1")
        );
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            control.lock().unwrap().pasted_redirect.as_deref(),
            Some("http://127.0.0.1:9999/callback?code=abc&state=s1")
        );
        assert_eq!(
            app.mcp_view.as_ref().unwrap().message.as_deref(),
            Some("Completing sign-in…")
        );
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.mcp_signin.is_none());
        assert!(control.lock().unwrap().cancelled);
        let view = app.mcp_view.as_ref().unwrap();
        assert!(view.login.is_none());
        assert_eq!(view.message.as_deref(), Some("Sign-in cancelled"));
        drop(sender);
    }

    #[test]
    fn mcp_command_manages_servers_and_writes_config() {
        let directory = tempfile::tempdir().unwrap();
        let config_dir = directory.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("mcp.json");
        std::fs::write(
            &config_path,
            r#"{
  "mcpServers": {
    "demo": {
      "command": "true",
      "enabled": false
    }
  }
}"#,
        )
        .unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().join("data");
        app.config_dir = config_dir;
        app.install_session(SessionManager::in_memory(directory.path()));

        run_command(&mut app, "mcp");
        let view = app.mcp_view.as_ref().unwrap();
        assert_eq!(view.snapshot.servers.len(), 1);
        assert_eq!(view.snapshot.servers[0].name, "demo");
        assert!(!directory.path().join("data").join("mcp.json").exists());
        assert_eq!(view.snapshot.servers[0].exposure, mcp::Exposure::Direct);

        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::NONE));
        let view = app.mcp_view.as_ref().unwrap();
        assert_eq!(view.snapshot.servers[0].exposure, mcp::Exposure::Search);
        assert!(view.message.as_deref().unwrap().contains("search"));
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(saved["mcpServers"]["demo"]["exposure"], "search");

        app.handle_event(key(KeyCode::Char('e'), KeyModifiers::NONE));
        let view = app.mcp_view.as_ref().unwrap();
        assert!(view.snapshot.servers[0].enabled);
        assert!(view.message.as_deref().unwrap().contains("enabled"));
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert!(saved["mcpServers"]["demo"].get("enabled").is_none());

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.mcp_view.as_ref().unwrap().detail);
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.mcp_view.as_ref().is_some_and(|view| !view.detail));
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.mcp_view.is_none());
        app.handle_event(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(app.mcp_view.is_none());
    }

    #[test]
    fn mcp_tools_picker_cycles_only_the_selected_tool() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let script = path.join("tools.py");
        std::fs::write(
            &script,
            r#"import json, sys

for line in sys.stdin:
    request = json.loads(line)
    if request["method"] == "initialize":
        result = {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }
    elif request["method"] == "tools/list":
        result = {"tools": [{"name": name, "inputSchema": {"type": "object"}}
                            for name in ["find-doc", "read-doc", "render-doc"]]}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#,
        )
        .unwrap();
        let config = serde_json::json!({
            "mcpServers": {
                "picker-fixture": {
                    "command": "python3",
                    "args": [script],
                    "toolExposure": {"find-*": "hidden"}
                }
            }
        });
        std::fs::write(path.join("mcp.json"), config.to_string()).unwrap();
        mcp::connect_all(path, path, path);
        // Disconnect before opening /mcp so the picker uses the discovered tool cache.
        mcp::set_enabled(path, path, "picker-fixture", false).unwrap();

        let mut app = App::new("qw".into());
        app.provider_data_dir = path.to_owned();
        app.config_dir = path.to_owned();
        app.install_session(SessionManager::in_memory(path));
        run_command(&mut app, "mcp");
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char('t'), KeyModifiers::NONE));
        for (code, expected) in [
            (KeyCode::End, "render-doc"),
            (KeyCode::Up, "read-doc"),
            (KeyCode::Home, "find-doc"),
            (KeyCode::PageDown, "render-doc"),
            (KeyCode::PageUp, "find-doc"),
            (KeyCode::Down, "read-doc"),
        ] {
            app.handle_event(key(code, KeyModifiers::NONE));
            let tool = app.mcp_view.as_ref().unwrap().selected_tool().unwrap();
            assert_eq!(tool.name, expected);
        }
        for (kind, expected) in [
            (MouseEventKind::ScrollUp, "find-doc"),
            (MouseEventKind::ScrollDown, "read-doc"),
        ] {
            app.handle_event(Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }));
            let tool = app.mcp_view.as_ref().unwrap().selected_tool().unwrap();
            assert_eq!(tool.name, expected);
        }

        for exposure in [
            mcp::Exposure::Search,
            mcp::Exposure::Hidden,
            mcp::Exposure::Direct,
        ] {
            app.handle_event(key(KeyCode::Char('x'), KeyModifiers::NONE));
            let tool = app.mcp_view.as_ref().unwrap().selected_tool().unwrap();
            assert_eq!(tool.name, "read-doc");
            assert_eq!(tool.exposure, exposure);

            let snapshot = mcp::snapshot(path, path, path);
            let status = &snapshot.servers[0];
            assert_eq!(status.exposure, mcp::Exposure::Direct);
            assert_eq!(status.tools[0].exposure, mcp::Exposure::Hidden);
            assert_eq!(status.tools[1].exposure, exposure);
            assert_eq!(status.tools[2].exposure, mcp::Exposure::Direct);
        }
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        let view = app.mcp_view.as_ref().unwrap();
        assert!(view.detail);
        assert!(view.tool_selection.is_none());

        app.handle_event(key(KeyCode::Char('t'), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char('n'), KeyModifiers::NONE));
        let edit = app.mcp_view.as_ref().unwrap().tool_edit.as_ref().unwrap();
        assert_eq!(edit.tool, "read-doc");
        assert_eq!(edit.name, "read-doc");
        app.handle_event(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_event(Event::Paste("read_file".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.mcp_view.as_ref().unwrap().tool_edit.is_none());
        let snapshot = mcp::snapshot(path, path, path);
        let tool = &snapshot.servers[0].tools[1];
        assert_eq!(tool.exposed_name, "mcp__picker_fixture__read_file");
        assert_eq!(tool.description, "read-doc");

        app.handle_event(key(KeyCode::Char('d'), KeyModifiers::NONE));
        let edit = app.mcp_view.as_ref().unwrap().tool_edit.as_ref().unwrap();
        assert_eq!(edit.field, 1);
        assert!(edit.description.is_empty());
        app.handle_event(Event::Paste("Read a document".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let snapshot = mcp::snapshot(path, path, path);
        let tool = &snapshot.servers[0].tools[1];
        assert_eq!(tool.exposed_name, "mcp__picker_fixture__read_file");
        assert_eq!(tool.description, "Read a document");
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path.join("mcp.json")).unwrap()).unwrap();
        assert_eq!(
            saved["mcpServers"]["picker-fixture"]["toolOverrides"]["read-doc"]["name"],
            "read_file"
        );
        assert_eq!(
            saved["mcpServers"]["picker-fixture"]["toolOverrides"]["read-doc"]["description"],
            "Read a document"
        );

        app.handle_event(key(KeyCode::Char('m'), KeyModifiers::NONE));
        let snapshot = mcp::snapshot(path, path, path);
        assert_eq!(
            snapshot.servers[0].tools[1].exposed_name,
            "picker_fixture__read_file"
        );
        app.handle_event(key(KeyCode::Char('p'), KeyModifiers::NONE));
        let snapshot = mcp::snapshot(path, path, path);
        assert_eq!(snapshot.servers[0].tools[1].exposed_name, "read_file");
        app.handle_event(key(KeyCode::Char('m'), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char('p'), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char('e'), KeyModifiers::NONE));
        for _ in 0..2 {
            app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        }
        app.handle_event(key(KeyCode::Char(' '), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Char(' '), KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let snapshot = mcp::snapshot(path, path, path);
        assert_eq!(snapshot.servers[0].tools[1].exposed_name, "read_file");
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path.join("mcp.json")).unwrap()).unwrap();
        let override_entry = &saved["mcpServers"]["picker-fixture"]["toolOverrides"]["read-doc"];
        assert_eq!(override_entry["mcpPrefix"], false);
        assert_eq!(override_entry["providerPrefix"], false);
        assert_eq!(override_entry["name"], "read_file");
        assert_eq!(override_entry["description"], "Read a document");
    }

    #[test]
    fn bifrost_login_collects_gateway_then_optional_key() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        run_command(&mut app, "providers");
        let selected = app
            .provider_view
            .as_ref()
            .unwrap()
            .statuses
            .iter()
            .position(|provider| provider.id == "bifrost")
            .unwrap();
        app.provider_view.as_mut().unwrap().selected = selected;

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.provider_view.as_ref().unwrap().entering_base_url);
        app.handle_event(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_event(Event::Paste("localhost:9090".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let view = app.provider_view.as_ref().unwrap();
        assert!(!view.entering_base_url);
        assert_eq!(view.input.as_deref(), Some(""));
        assert_eq!(
            view.base_url.as_deref(),
            Some("http://localhost:9090/openai/v1")
        );

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let view = app.provider_view.as_ref().unwrap();
        assert!(view.input.is_none());
        assert!(view.statuses[0].logged_in);
        assert_eq!(
            providers::base_url(directory.path(), "bifrost").as_deref(),
            Some("http://localhost:9090/openai/v1")
        );
    }

    #[test]
    fn llamacpp_login_asks_for_the_server_url_then_an_optional_key() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        run_command(&mut app, "providers");
        let selected = app
            .provider_view
            .as_ref()
            .unwrap()
            .statuses
            .iter()
            .position(|provider| provider.id == "llamacpp")
            .unwrap();
        app.provider_view.as_mut().unwrap().selected = selected;

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let view = app.provider_view.as_ref().unwrap();
        assert!(view.entering_base_url);
        assert_eq!(view.input.as_deref(), Some("http://127.0.0.1:8080/v1"));

        app.handle_event(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_event(Event::Paste("ftp://127.0.0.1".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let view = app.provider_view.as_ref().unwrap();
        assert!(view.entering_base_url);
        assert!(
            view.message
                .as_deref()
                .unwrap()
                .starts_with("Invalid llama.cpp URL")
        );

        app.handle_event(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_event(Event::Paste("127.0.0.1:8123".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let view = app.provider_view.as_ref().unwrap();
        assert!(!view.entering_base_url);
        assert_eq!(view.input.as_deref(), Some(""));
        assert_eq!(view.base_url.as_deref(), Some("http://127.0.0.1:8123/v1"));

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        let view = app.provider_view.as_ref().unwrap();
        assert!(view.input.is_none());
        assert!(
            view.statuses
                .iter()
                .find(|status| status.id == "llamacpp")
                .unwrap()
                .logged_in
        );
        assert_eq!(
            providers::base_url(directory.path(), "llamacpp").as_deref(),
            Some("http://127.0.0.1:8123/v1")
        );
    }

    #[test]
    fn provider_visibility_key_toggles_models_without_removing_cache() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        run_command(&mut app, "providers");
        app.provider_view.as_mut().unwrap().selected = 0;

        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::NONE));
        assert!(app.provider_view.as_ref().unwrap().statuses[0].models_hidden);
        assert!(
            app.provider_view.as_ref().unwrap().statuses[0]
                .fetched_at
                .is_none()
        );
        app.handle_event(key(KeyCode::Char('h'), KeyModifiers::NONE));
        assert!(!app.provider_view.as_ref().unwrap().statuses[0].models_hidden);
    }

    #[test]
    fn tree_jumps_folds_and_alt_enter_re_edits_a_user_message() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("first prompt".into()))
            .unwrap();
        session
            .append_message(ChatItem::Assistant("answer".into()))
            .unwrap();
        session
            .append_message(ChatItem::User("second prompt".into()))
            .unwrap();

        let mut app = App::new("qw".into());
        app.install_session(session);
        run_command(&mut app, "tree");
        let view = app.tree_view.as_ref().unwrap();
        assert_eq!(view.entries.len(), 3);
        assert_eq!(view.selected, 2);

        app.handle_event(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.tree_view.as_ref().unwrap().selected, 0);
        app.handle_event(key(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(app.tree_view.as_ref().unwrap().entries[0].collapsed);
        assert_eq!(app.tree_view.as_ref().unwrap().entries.len(), 1);
        app.handle_event(key(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(app.tree_view.as_ref().unwrap().entries.len(), 3);

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.tree_view.is_none());
        assert!(app.editor.is_empty());
        assert_eq!(app.chat.len(), 1);
        assert!(matches!(&app.chat[0], ChatItem::User(text) if text == "first prompt"));

        run_command(&mut app, "tree");
        app.handle_event(key(KeyCode::Home, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::ALT));
        assert!(app.tree_view.is_none());
        assert_eq!(app.editor.text(), "first prompt");
        assert!(app.chat.is_empty());
    }

    #[test]
    fn clear_creates_a_new_root_in_the_same_session() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("old root".into()))
            .unwrap();
        session
            .append_message(ChatItem::Assistant("old answer".into()))
            .unwrap();

        let mut app = App::new("qw".into());
        app.install_session(session);
        run_command(&mut app, "clear");
        app.handle_event(Event::Paste("new root".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.session.tree().len(), 2);
        assert_eq!(
            app.session.tree()[1].entry.message,
            Some(ChatItem::User("new root".into()))
        );
    }

    #[test]
    fn ctrl_k_deletes_the_current_prompt_line() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("one\ntwo".into()));
        app.handle_event(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_event(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(app.editor.text(), "one");
    }

    #[test]
    fn ctrl_x_queues_copy_only_when_selection_has_text() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(app.take_action(), None);

        app.selected_text = Some("selected".into());
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(app.take_action(), Some(AppAction::CopySelection));
    }

    #[test]
    fn live_tool_output_keeps_exactly_the_limit_with_or_without_final_newline() {
        for ending in ["", "\n"] {
            let mut text = format!("old\n{}end{ending}", "line\n".repeat(1999));
            trim_live_tool_output(&mut text);
            assert_eq!(text.lines().count(), 2000);
            assert!(text.starts_with("line"));
            assert!(text.ends_with(&format!("end{ending}")));
        }
    }

    #[test]
    fn live_tool_output_updates_one_visible_item_and_persists_completion_once() {
        let tool = |result: &str, elapsed| ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_live".into(),
            name: "bash".into(),
            arguments: r#"{"command":"printf live"}"#.into(),
            result: result.into(),
            is_error: false,
            timing: Timing::new(elapsed, elapsed),
        };
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([
                    StreamUpdate::ToolStart(tool("", 0)),
                    StreamUpdate::ToolOutput {
                        id: "call_live".into(),
                        delta: "live".into(),
                    },
                    StreamUpdate::ToolComplete(tool("live", 40)),
                ]),
                done: Some(Vec::new()),
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("run it".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));

        app.poll_harness();
        let tools = app
            .chat
            .iter()
            .filter(|item| matches!(item, ChatItem::ToolCall { id, .. } if id == "call_live"))
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), 1);
        assert!(
            matches!(tools[0], ChatItem::ToolCall { result, timing, .. } if result == "live" && timing.current == std::time::Duration::from_millis(40))
        );
        let persisted = app
            .session
            .chat_items()
            .iter()
            .filter(|item| matches!(item, ChatItem::ToolCall { id, .. } if id == "call_live"))
            .count();
        assert_eq!(persisted, 1);
    }

    #[test]
    fn live_tool_timing_counts_up_and_clears_on_completion() {
        let mut app = App::new("qw".into());
        app.set_chat(vec![ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_live".into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5","timeout":30}"#.into(),
            result: String::new(),
            is_error: false,
            timing: Timing::new(0, 0),
        }]);
        app.live_tools.insert(
            "call_live".into(),
            std::time::Instant::now() - std::time::Duration::from_millis(1_234),
        );
        app.tick_live_tool();
        let timing = match &app.chat[0] {
            ChatItem::ToolCall { timing, .. } => *timing,
            _ => unreachable!(),
        };
        assert!(timing.current >= std::time::Duration::from_millis(1_200));

        app.complete_live_tool(ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_live".into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5","timeout":30}"#.into(),
            result: "done".into(),
            is_error: false,
            timing: Timing::new(1_500, 1_500),
        });
        assert!(app.live_tools.is_empty());
        assert!(matches!(
            &app.chat[0],
            ChatItem::ToolCall { timing, .. } if timing.current == std::time::Duration::from_millis(1_500)
        ));
    }

    #[test]
    fn reused_tool_ids_never_replace_or_abort_earlier_results() {
        let tool = |result: &str| ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_0".into(),
            name: "bash".into(),
            arguments: "{}".into(),
            result: result.into(),
            is_error: false,
            timing: Timing::new(0, 0),
        };
        let mut app = App::new("qw".into());
        app.push_chat(tool("first"));
        app.queue_live_tool(tool(""));
        app.start_live_tool(tool(""));
        app.complete_live_tool(tool("second"));
        app.start_live_tool(tool(""));
        app.abort_live_tools();
        assert_eq!(app.chat.len(), 3);
        assert_eq!(app.chat[0], tool("first"));
        assert_eq!(app.chat[1], tool("second"));
        assert!(matches!(
            app.chat[2],
            ChatItem::ToolCall { is_error: true, .. }
        ));
    }

    #[test]
    fn concurrent_live_tools_tick_and_complete_independently() {
        let tool = |id: &str| ChatItem::ToolCall {
            images: Vec::new(),
            id: id.into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5"}"#.into(),
            result: String::new(),
            is_error: false,
            timing: Timing::new(0, 0),
        };
        let mut app = App::new("qw".into());
        app.set_chat(vec![tool("call_0"), tool("call_1")]);
        let started = std::time::Instant::now() - std::time::Duration::from_millis(500);
        app.live_tools.insert("call_0".into(), started);
        app.live_tools.insert("call_1".into(), started);

        app.tick_live_tool();
        assert!(app.chat.iter().all(|item| {
            matches!(item, ChatItem::ToolCall { timing, .. }
                if timing.current >= std::time::Duration::from_millis(400))
        }));

        app.update_live_tool("call_1", "partial");
        assert!(matches!(
            &app.chat[1],
            ChatItem::ToolCall { result, .. } if result == "partial"
        ));

        app.complete_live_tool(ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_0".into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5"}"#.into(),
            result: "failed".into(),
            is_error: true,
            timing: Timing::new(900, 900),
        });
        assert_eq!(app.live_tools.len(), 1);
        assert!(app.live_tools.contains_key("call_1"));
        assert!(matches!(
            &app.chat[0],
            ChatItem::ToolCall { is_error: true, result, .. } if result == "failed"
        ));

        app.complete_live_tool(ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5"}"#.into(),
            result: "also done".into(),
            is_error: false,
            timing: Timing::new(950, 950),
        });
        assert!(app.live_tools.is_empty());
    }

    #[test]
    fn ctrl_c_marks_every_live_tool_failed() {
        let tool = |id: &str| ChatItem::ToolCall {
            images: Vec::new(),
            id: id.into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5"}"#.into(),
            result: "partial".into(),
            is_error: false,
            timing: Timing::new(0, 0),
        };
        let mut app = App::new("qw".into());
        app.set_chat(vec![tool("call_0"), tool("call_1")]);
        let started = std::time::Instant::now();
        app.live_tools.insert("call_0".into(), started);
        app.live_tools.insert("call_1".into(), started);
        let queued = ChatItem::ToolCall {
            images: Vec::new(),
            id: "call_2".into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5"}"#.into(),
            result: String::new(),
            is_error: false,
            timing: Timing::new(0, 0),
        };
        app.queue_live_tool(queued);
        app.harness = Box::new(RunningHarness { running: true });

        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));

        assert!(app.live_tools.is_empty());
        assert!(app.queued_tools.is_empty());
        assert_eq!(
            app.chat
                .iter()
                .filter(|item| {
                    matches!(item, ChatItem::ToolCall { is_error: true, result, .. }
                        if result.contains("Command aborted"))
                })
                .count(),
            3
        );
    }

    #[test]
    fn queued_tools_render_before_starting_and_do_not_tick_until_started() {
        let tool = |id: &str| ChatItem::ToolCall {
            images: Vec::new(),
            id: id.into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5"}"#.into(),
            result: String::new(),
            is_error: false,
            timing: Timing::new(0, 0),
        };
        let mut app = App::new("qw".into());
        app.queue_live_tool(tool("call_0"));
        app.queue_live_tool(tool("call_1"));
        assert_eq!(app.chat.len(), 2);
        assert_eq!(app.queued_tools.len(), 2);
        assert!(app.live_tools.is_empty());

        app.start_live_tool(tool("call_0"));
        assert_eq!(app.chat.len(), 2);
        assert_eq!(app.queued_tools.len(), 1);
        assert!(app.live_tools.contains_key("call_0"));
        app.tick_live_tool();
        assert!(matches!(
            &app.chat[0],
            ChatItem::ToolCall { timing, .. } if timing.current > std::time::Duration::ZERO
        ));
        assert!(matches!(
            &app.chat[1],
            ChatItem::ToolCall { timing, .. } if timing.current == std::time::Duration::ZERO
        ));
    }

    #[test]
    fn typing_resets_the_cursor_blink_timer() {
        let mut app = App::new("qw".into());
        app.set_cursor_blink(false);
        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
        )));
        assert!(app.cursor_visible());
        assert!(app.take_cursor_blink_reset());
        assert!(!app.take_cursor_blink_reset());

        app.set_cursor_blink(false);
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)));
        assert!(!app.cursor_visible());
        assert!(!app.take_cursor_blink_reset());

        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Backspace,
            KeyModifiers::NONE,
        )));
        assert!(app.cursor_visible());
        assert!(app.take_cursor_blink_reset());

        app.set_cursor_blink(false);
        app.handle_event(Event::Paste("bc".into()));
        assert!(app.cursor_visible());
        assert!(app.take_cursor_blink_reset());
    }

    #[test]
    fn cursor_is_solid_inside_a_prompt_line() {
        let mut app = App::new("qw".into());
        app.set_cursor_blink(false);
        app.editor.set_text("abc");
        app.editor.set_cursor(1);
        assert!(app.cursor_visible());

        app.editor.set_cursor(3);
        assert!(!app.cursor_visible());

        app.editor.set_text("ab\ncd");
        app.editor.set_cursor(2);
        assert!(!app.cursor_visible(), "before a newline is a line end");
        app.editor.set_cursor(3);
        assert!(
            app.cursor_visible(),
            "start of a non-empty line is inside it"
        );
    }

    #[test]
    fn ctrl_o_toggles_tool_content() {
        let mut app = App::new("qw".into());
        assert!(!app.show_tool_content);
        app.handle_event(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(app.show_tool_content);
        assert_eq!(app.status.active_modes, vec!["vtools".to_owned()]);
        app.handle_event(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(!app.show_tool_content);
        assert!(app.status.active_modes.is_empty());
    }

    #[test]
    fn ctrl_t_toggles_thinking_traces() {
        let mut app = App::new("qw".into());
        assert!(!app.show_thinking);
        app.handle_event(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(app.show_thinking);
        assert_eq!(app.status.active_modes, vec!["vthink".to_owned()]);
        app.handle_event(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(!app.show_thinking);
        assert!(app.status.active_modes.is_empty());
    }

    #[test]
    fn external_editor_is_requested_and_thinking_cycles() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert_eq!(app.take_action(), Some(AppAction::OpenExternalEditor));
        assert_eq!(app.take_action(), None);

        assert_eq!(app.status.thinking_level, "medium");
        app.handle_event(key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.status.thinking_level, "high");
        app.handle_event(key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.status.thinking_level, "off");
    }

    #[test]
    fn arrows_move_the_prompt_cursor_while_the_command_menu_is_open() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Char('x'), KeyModifiers::ALT));
        app.handle_event(Event::Paste("t".into()));
        assert!(app.menu().is_some());
        app.handle_event(key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.editor.wrapped(80).cursor_column, 0);
        assert!(app.menu().is_some());
        app.handle_event(key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.editor.wrapped(80).cursor_column, 1);
    }

    #[test]
    fn switching_projects_refreshes_file_completion_for_the_same_draft() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("query-old"), "").unwrap();
        std::fs::write(second.path().join("query-new"), "").unwrap();
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(first.path()));
        app.handle_event(Event::Paste("@query".into()));
        assert_eq!(app.menu().unwrap().items[0].label, "query-old");
        app.install_session(SessionManager::in_memory(second.path()));
        app.sync_menu();
        assert_eq!(app.menu().unwrap().items[0].label, "query-new");
        assert_eq!(app.status.directory, project_label(second.path()));
    }

    #[test]
    fn at_mentions_open_a_file_menu_and_insert_the_path() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("src")).unwrap();
        std::fs::write(directory.path().join("src/main.rs"), "").unwrap();

        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.handle_event(Event::Paste("look at @src/ma".into()));
        app.sync_menu();
        let menu = app.menu().unwrap();
        assert_eq!(menu.kind, crate::menu::MenuKind::Files);
        assert!(menu.items.iter().any(|item| item.label == "main.rs"));

        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "look at @src/main.rs ");
        assert!(app.menu().is_none());
    }

    #[test]
    fn streaming_updates_the_preview_without_duplicating_the_final_message() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([
                    StreamUpdate::Text("hel".into()),
                    StreamUpdate::Text("lo".into()),
                ]),
                done: Some(vec![ChatItem::Assistant("hello".into())]),
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("hi".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.poll_harness();

        let assistants = app
            .chat
            .iter()
            .filter(|item| matches!(item, ChatItem::Assistant(_)))
            .count();
        assert_eq!(assistants, 1);
        assert!(
            app.chat
                .iter()
                .any(|item| matches!(item, ChatItem::Assistant(text) if text == "hello"))
        );
        assert_eq!(app.status.state, SessionState::Done);
    }

    #[test]
    fn streamed_tool_items_commit_before_the_final_answer() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: std::collections::VecDeque::from([
                    StreamUpdate::Thinking("planning".into()),
                    StreamUpdate::Item(ChatItem::ToolCall {
                        images: Vec::new(),
                        id: "call_1".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                        result: "ok".into(),
                        is_error: false,
                        timing: Timing::new(120, 120),
                    }),
                ]),
                done: Some(vec![
                    ChatItem::Thinking(crate::chat::Thinking::new("planning")),
                    ChatItem::Assistant("finished".into()),
                ]),
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("run it".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.poll_harness();

        let tool = app
            .chat
            .iter()
            .position(|item| matches!(item, ChatItem::ToolCall { .. }))
            .unwrap();
        let answer = app
            .chat
            .iter()
            .position(|item| matches!(item, ChatItem::Assistant(text) if text == "finished"))
            .unwrap();
        assert!(tool < answer);
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::Thinking(thinking) if thinking.text == "planning")
        }));
        assert!(app.session.chat_items().iter().any(|item| {
            matches!(item, ChatItem::ToolCall { name, timing, .. } if name == "bash" && timing.current == std::time::Duration::from_millis(120))
        }));
    }

    #[test]
    fn thinking_levels_follow_the_selected_model() {
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.current_model = Some(ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test".into(),
            context_window: Some(1_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: vec!["max".into(), "high".into(), "off".into()],
            default_thinking_level: "high".into(),
            apis: std::collections::BTreeMap::new(),
        });
        app.status.thinking_level = "medium".into();
        let model = app.current_model.clone().unwrap();
        app.apply_model(model);
        assert_eq!(app.status.thinking_level, "high");

        app.handle_event(key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.status.thinking_level, "max");
        app.handle_event(key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.status.thinking_level, "off");
        app.handle_event(key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.status.thinking_level, "high");
    }

    #[test]
    fn shift_tab_cycles_thinking_levels_from_low_to_high() {
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.current_model = Some(ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test".into(),
            context_window: Some(1_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: vec!["max".into(), "low".into(), "high".into(), "medium".into()],
            default_thinking_level: "low".into(),
            apis: std::collections::BTreeMap::new(),
        });
        app.status.thinking_level = "low".into();
        for expected in ["medium", "high", "max", "low"] {
            app.handle_event(key(KeyCode::BackTab, KeyModifiers::SHIFT));
            assert_eq!(app.status.thinking_level, expected);
        }
    }

    fn goal_test_app() -> App {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(QueueHarness {
                running: false,
                log: std::sync::Arc::default(),
                updates: std::sync::Arc::default(),
                pending: std::sync::Arc::default(),
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app
    }

    fn activate_goal_without_a_turn(app: &mut App, objective: &str) {
        app.goal.set(objective);
        app.sync_active_modes();
    }

    fn evaluation_runner(app: &App, reached: bool, reason: &str) -> GoalRun {
        GoalRun {
            generation: app.goal.generation(),
            cost_usd: 0.0,
            result: Ok(goal::Evaluation {
                reached,
                reason: reason.into(),
                usage: providers::Usage::default(),
            }),
        }
    }

    #[test]
    fn manual_compaction_preserves_partial_output_and_unsent_messages() {
        let mut app = goal_test_app();
        start_queue_run(&mut app);
        app.append_stream_delta("partial answer");
        app.handle_event(Event::Paste("not delivered".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.editor.set_text("draft");
        run_command(&mut app, "compact");
        assert!(!app.harness.is_running());
        assert_eq!(app.status.state, SessionState::Done);
        assert_eq!(app.editor.text(), "not delivered\ndraft");
        assert!(
            app.session
                .chat_items()
                .contains(&ChatItem::Assistant("partial answer".into()))
        );
    }

    #[test]
    fn clear_detaches_pending_work_even_without_changing_session_id() {
        let mut app = goal_test_app();
        activate_goal_without_a_turn(&mut app, "old goal");
        app.goal_pending_continuation = Some("stale prompt".into());
        let (_sender, receiver) = mpsc::channel();
        app.aside_runs.push(receiver);
        run_command(&mut app, "clear");
        app.poll_goal();
        assert!(!app.harness.is_running());
        assert!(app.aside_runs.is_empty());
        assert!(app.goal.objective().is_none());
        assert!(app.chat.is_empty());
    }

    #[test]
    fn ctrl_c_pauses_an_evaluation_instead_of_quitting() {
        let mut app = goal_test_app();
        activate_goal_without_a_turn(&mut app, "test");
        let (_sender, receiver) = mpsc::channel();
        app.goal_evaluation = Some(receiver);
        app.status.state = SessionState::Evaluating;
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.goal.status(), goal::GoalStatus::Paused);
        assert_eq!(app.status.state, SessionState::Done);
        assert!(!app.should_quit());
    }

    #[test]
    fn late_goal_verdict_cannot_complete_a_newer_turn() {
        let mut app = goal_test_app();
        activate_goal_without_a_turn(&mut app, "test");
        let mut old = evaluation_runner(&app, true, "old turn");
        old.cost_usd = 0.25;
        app.goal_pending_eval = true;
        app.apply_goal_evaluation(old);
        assert!(app.goal.is_active());
        assert!(app.goal_pending_eval);
        assert_eq!(app.status.cost_usd, 0.25);
        assert_eq!(app.session.total_cost(), 0.25);
    }

    #[test]
    fn failed_goal_turns_pause_and_discard_old_verdicts() {
        let mut app = App::with_harness("qw".into(), Box::new(RetryHarness::new(true)));
        app.set_goal("fix it");
        assert_eq!(app.goal.status(), goal::GoalStatus::Paused);
        app.resume_goal();
        assert!(app.goal_pending_eval);

        let (sender, receiver) = mpsc::channel();
        app.goal_evaluation = Some(receiver);
        app.harness = Box::new(AsyncHarness {
            pending: Some(vec![ChatItem::Error {
                source: "provider".into(),
                body: "failed".into(),
                timing: Timing::new(0, 0),
            }]),
            running: false,
        });
        app.dispatch_prompt("new attempt");
        sender
            .send(evaluation_runner(&app, true, "old turn"))
            .unwrap();
        app.poll_harness();
        app.poll_goal();
        assert_eq!(app.goal.status(), goal::GoalStatus::Paused);
        assert!(!app.goal_pending_eval);
        assert!(app.goal_evaluation.is_none());
    }

    #[test]
    fn a_goal_set_during_another_turn_starts_when_idle() {
        let mut app = goal_test_app();
        app.dispatch_prompt("unrelated turn");
        app.set_goal("new objective");
        app.poll_goal();
        assert!(app.goal_pending_continuation.is_some());
        app.harness.cancel();
        app.poll_goal();
        assert!(app.harness.is_running());
        assert!(app.goal_pending_continuation.is_none());
        assert!(
            matches!(app.chat.last(), Some(ChatItem::Context(text)) if text.contains("new objective"))
        );
    }

    #[test]
    fn setting_a_goal_activates_goal_mode_and_starts_a_turn() {
        let mut app = goal_test_app();
        app.set_goal("fix the failing test");

        assert!(app.goal.is_active());
        assert_eq!(app.goal.objective(), Some("fix the failing test"));
        assert_eq!(app.status.active_modes, vec!["goal".to_owned()]);
        assert!(app.harness.is_running());
        assert!(app.chat.iter().any(
            |item| matches!(item, ChatItem::Context(text) if text.contains("fix the failing test"))
        ));
        assert!(!app.chat.iter().any(
            |item| matches!(item, ChatItem::User(text) if text.contains("fix the failing test"))
        ));
        assert!(
            !app.prompt_history()
                .iter()
                .any(|text| text.contains("fix the failing test"))
        );
        assert!(app.session.context_items().iter().any(
            |item| matches!(item, ChatItem::Context(text) if text.contains("fix the failing test"))
        ));

        app.pause_goal();
        assert_eq!(app.goal.status(), goal::GoalStatus::Paused);
        assert!(app.status.active_modes.is_empty());

        app.resume_goal();
        assert!(app.goal.is_active());
        assert_eq!(app.status.active_modes, vec!["goal".to_owned()]);
    }

    fn pushed_aside(app: &mut App) -> mpsc::Sender<AsideResult> {
        let (sender, receiver) = mpsc::channel();
        app.aside_runs.push(receiver);
        app.sync_active_modes();
        sender
    }

    fn aside_answer(question: &str, answer: &str, reached: bool) -> AsideResult {
        AsideResult {
            question: question.into(),
            elapsed: Duration::from_millis(1_200),
            cost_usd: 0.0,
            outcome: if reached {
                Ok(aside::AsideAnswer {
                    text: answer.into(),
                    usage: providers::Usage::default(),
                })
            } else {
                Err(anyhow::anyhow!(answer.to_owned()))
            },
        }
    }

    #[test]
    fn asides_track_in_flight_count_and_stay_out_of_context() {
        let mut app = goal_test_app();
        app.push_chat(ChatItem::User("main question".into()));
        app.push_chat(ChatItem::Assistant("main answer".into()));

        let first = pushed_aside(&mut app);
        let second = pushed_aside(&mut app);
        assert_eq!(app.status.active_modes, vec!["2aside".to_owned()]);

        first.send(aside_answer("why?", "because", true)).unwrap();
        app.poll_asides();
        assert_eq!(app.status.active_modes, vec!["1aside".to_owned()]);
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::System { name, params, body, .. }
                if name == "aside" && params == "why?" && body == "because")
        }));
        let aside_index = app
            .chat
            .iter()
            .position(|item| matches!(item, ChatItem::System { name, .. } if name == "aside"))
            .unwrap();
        assert!(
            app.tool_content_expanded(aside_index),
            "a newly delivered aside starts expanded"
        );
        assert!(app.session.chat_items().iter().any(|item| matches!(
            item,
            ChatItem::System { name, params, body, .. }
                if name == "aside" && params == "why?" && body == "because"
        )));
        assert!(!app.session.context_items().iter().any(|item| matches!(
            item,
            ChatItem::System { name, .. } if name == "aside"
        )));
        assert!(
            !app.session
                .context_items()
                .iter()
                .any(|item| { matches!(item, ChatItem::System { name, .. } if name == "aside") })
        );

        second
            .send(aside_answer("failed?", "network down", false))
            .unwrap();
        app.poll_asides();
        assert!(app.status.active_modes.is_empty());
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::Error { source, body, .. }
                if source == "aside" && body.contains("network down"))
        }));
    }

    #[test]
    fn aside_requires_a_question_and_a_model() {
        let mut app = App::new("qw".into());
        app.start_aside("   ");
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::System { name, body, .. }
                if name == "aside" && body.contains("Usage: /aside"))
        }));

        app.start_aside("why?");
        assert!(app.aside_runs.is_empty());
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::Error { source, body, .. }
                if source == "aside" && body.contains("Select a model"))
        }));
    }

    #[test]
    fn switching_sessions_clears_in_flight_asides() {
        let mut app = goal_test_app();
        let sender = pushed_aside(&mut app);
        assert_eq!(app.status.active_modes, vec!["1aside".to_owned()]);

        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        assert!(app.aside_runs.is_empty());
        assert!(app.status.active_modes.is_empty());
        drop(sender);
    }

    #[test]
    fn a_failed_goal_evaluation_leaves_the_eval_state() {
        let mut app = goal_test_app();
        activate_goal_without_a_turn(&mut app, "fix the test");
        app.push_chat(ChatItem::Assistant("finished".into()));
        app.status.state = SessionState::Evaluating;

        app.fail_goal("evaluator unavailable");

        assert_eq!(app.status.state, SessionState::Done);
        assert_eq!(app.goal.status(), goal::GoalStatus::Paused);
    }

    #[test]
    fn a_reached_goal_ends_the_loop_and_clears_goal_mode() {
        let mut app = goal_test_app();
        activate_goal_without_a_turn(&mut app, "fix the test");

        app.apply_goal_evaluation(evaluation_runner(&app, true, "the test passes"));

        assert_eq!(app.goal.status(), goal::GoalStatus::Reached);
        assert_eq!(app.goal.loops(), 1);
        assert_eq!(app.goal.last_reason(), Some("the test passes"));
        assert!(app.status.active_modes.is_empty());
        assert!(app.goal_pending_continuation.is_none());
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::System { name, body, .. }
                    if name == "goal" && body.contains("Goal reached"))
        }));
    }

    #[test]
    fn an_unreached_goal_with_tool_use_continues_the_loop() {
        let mut app = goal_test_app();
        activate_goal_without_a_turn(&mut app, "fix the test");
        app.goal_last_turn_used_tools = true;

        app.apply_goal_evaluation(evaluation_runner(&app, false, "the test still fails"));
        assert!(app.goal.is_active());
        assert_eq!(app.goal.loops(), 1);
        assert!(app.goal_pending_continuation.is_some());

        app.poll_goal();
        assert!(app.harness.is_running());
        assert!(!app.goal_last_turn_used_tools);
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::Context(text)
                if text.contains("fix the test") && text.contains("the test still fails"))
        }));
        assert!(
            !app.prompt_history()
                .iter()
                .any(|text| text.contains("still fails"))
        );
    }

    #[test]
    fn an_unreached_goal_without_tool_use_pauses_to_avoid_spinning() {
        let mut app = goal_test_app();
        activate_goal_without_a_turn(&mut app, "fix the test");
        app.goal_last_turn_used_tools = false;

        app.apply_goal_evaluation(evaluation_runner(&app, false, "no progress"));

        assert_eq!(app.goal.status(), goal::GoalStatus::Paused);
        assert!(app.status.active_modes.is_empty());
        assert!(app.goal_pending_continuation.is_none());
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::System { name, body, .. }
                if name == "goal" && body.contains("no tool calls"))
        }));
    }

    #[test]
    fn active_runs_queue_a_second_submission_instead_of_rejecting_it() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(QueueLog::default()));
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(QueueHarness {
                running: false,
                log: std::sync::Arc::clone(&log),
                updates: std::sync::Arc::default(),
                pending: std::sync::Arc::default(),
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("first".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.harness.is_running());

        app.handle_event(Event::Paste("second".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.editor.is_empty());
        assert_eq!(log.lock().unwrap().steered, ["second"]);
        assert_eq!(
            app.chat
                .iter()
                .filter(|item| matches!(item, ChatItem::User(_)))
                .count(),
            1
        );
    }

    #[test]
    fn provider_failure_preserves_partial_response_and_restores_queued_draft() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                updates: [
                    StreamUpdate::Thinking("thought".into()),
                    StreamUpdate::Text("prefix".into()),
                ]
                .into(),
                done: Some(vec![ChatItem::Error {
                    source: "provider".into(),
                    body: "Connection lost".into(),
                    timing: Timing::new(0, 0),
                }]),
                running: true,
            }),
        );
        app.install_session(SessionManager::in_memory(std::path::Path::new(".")));
        app.push_chat(ChatItem::User("prompt".into()));
        app.steer_queue.push_back("keep this".into());
        app.editor.set_text("existing draft");
        app.poll_harness();

        let persisted = app.session.chat_items();
        assert!(
            matches!(&persisted[1], ChatItem::Thinking(thinking) if thinking.text == "thought")
        );
        assert!(matches!(&persisted[2], ChatItem::Assistant(text) if text == "prefix"));
        assert!(app.last_request_failed_or_aborted());
        assert_eq!(app.editor.text(), "keep this\nexisting draft");
    }

    #[test]
    fn rejected_queue_submission_leaves_editor_unchanged() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(StreamHarness {
                running: true,
                ..StreamHarness::default()
            }),
        );
        app.editor.set_text("keep the exact draft  ");
        app.queue_prompt(QueueKind::Steer);
        assert_eq!(app.editor.text(), "keep the exact draft  ");
        assert_eq!(app.queued_message_count(), 0);
    }

    #[test]
    fn streaming_previews_do_not_overwrite_or_remove_interleaved_items() {
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.append_stream_delta("partial");
        app.push_chat_item(ChatItem::System {
            name: "models".into(),
            params: String::new(),
            body: "Default saved.".into(),
            timing: Timing::new(0, 0),
        });
        app.append_stream_delta(" response");

        assert!(matches!(&app.chat[1], ChatItem::System { body, .. } if body == "Default saved."));
        assert!(matches!(&app.chat[0], ChatItem::Assistant(text) if text == "partial response"));
        app.finish_streaming();
        assert_eq!(app.chat.len(), 1);
        assert!(matches!(&app.chat[0], ChatItem::System { .. }));
    }

    #[test]
    fn installing_a_session_cancels_the_previous_run() {
        let mut app = App::with_harness(
            "qw".into(),
            Box::new(AsyncHarness {
                pending: Some(vec![ChatItem::Assistant("old response".into())]),
                running: false,
            }),
        );
        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        app.handle_event(Event::Paste("first".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.harness.is_running());

        app.install_session(SessionManager::in_memory(&std::env::current_dir().unwrap()));
        assert!(!app.harness.is_running());
        app.poll_harness();
        assert!(app.chat.is_empty());
    }

    #[test]
    fn configured_model_and_inherited_level_survive_resume() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        app_provider_catalog(directory.path(), "alpha", Some(128_000));
        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        app.set_configured_model("opencode-go", "alpha");
        app.install_session(SessionManager::new(directory.path(), Some(&sessions), true));
        app.status.thinking_level = "high".into();
        app.editor.set_text("question");
        app.submit();
        let saved = SessionManager::open(app.session.file().unwrap(), Some(&sessions)).unwrap();
        assert_eq!(saved.model(), Some(("opencode-go".into(), "alpha".into())));
        assert_eq!(saved.thinking_level().as_deref(), Some("high"));
    }

    #[test]
    fn restoring_a_model_preserves_saved_context_usage() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        app_provider_catalog(directory.path(), "context-model", Some(100_000));

        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("hello".into()))
            .unwrap();
        session
            .append_model_change("opencode-go", "context-model")
            .unwrap();
        session
            .append_usage(SessionUsage {
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 20,
                cache_write_tokens: 10,
                context_tokens: 180,
                context_estimated: false,
                context_prompt_tokens: 130,
                context_cache_read_tokens: 20,
                context_cache_write_tokens: 10,
                cost_usd: 0.01,
                missed_tokens: 0,
                missed_cost: 0.0,
            })
            .unwrap();

        let mut app = App::new("qw".into());
        app.provider_data_dir = directory.path().to_owned();
        app.config_dir = directory.path().to_owned();
        app.install_session(session);
        assert_eq!(app.status.context_used, 180);
        assert_eq!(app.status.context_limit, 100_000);
    }

    #[test]
    fn file_completion_advances_past_an_existing_separator() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("main.rs"), "").unwrap();
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.editor.set_text("use @ma please");
        app.editor.set_cursor("use @ma".len());
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "use @main.rs please");
        assert_eq!(app.editor.cursor(), "use @main.rs ".len());
    }

    #[test]
    fn completing_a_file_inside_a_quoted_directory_keeps_one_closing_quote() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("my dir")).unwrap();
        std::fs::write(directory.path().join("my dir/file.txt"), "").unwrap();
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.handle_event(Event::Paste("look at @my".into()));
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "look at @\"my dir/\"");
        app.handle_event(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "look at @\"my dir/file.txt\" ");
    }

    #[test]
    fn selecting_a_directory_immediately_continues_file_completion() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("src/nested")).unwrap();
        std::fs::write(directory.path().join("src/nested/main.rs"), "").unwrap();
        let mut app = App::new("qw".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.handle_event(Event::Paste("@sr".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.editor.text(), "@src/");
        app.sync_menu();
        let menu = app.menu().unwrap();
        assert_eq!(menu.kind, MenuKind::Files);
        assert!(menu.items.iter().any(|item| item.label == "nested/"));
    }

    fn app_provider_catalog(data_dir: &Path, id: &str, context_window: Option<u64>) {
        app_provider_catalog_with_models(data_dir, &[(id, id)], context_window);
    }

    fn app_provider_catalog_with_models(
        data_dir: &Path,
        models: &[(&str, &str)],
        context_window: Option<u64>,
    ) {
        providers::login(data_dir, "opencode-go", "test-key").unwrap();
        providers::save_cache(
            data_dir,
            &providers::CachedCatalog {
                provider: "opencode-go".into(),
                endpoint: "https://opencode.ai/inference/go/v1/models".into(),
                fetched_at: 1,
                models: models
                    .iter()
                    .map(|(id, name)| providers::ModelEndpoint {
                        input: Vec::new(),
                        id: (*id).into(),
                        name: (*name).into(),
                        apis: std::collections::BTreeMap::new(),
                        context_window,
                        max_context_window: None,
                        max_tokens: None,
                        input_cost: 0.0,
                        output_cost: 0.0,
                        cache_read_cost: 0.0,
                        cache_write_cost: 0.0,
                        thinking_levels: Vec::new(),
                        default_thinking_level: String::new(),
                    })
                    .collect(),
            },
        )
        .unwrap();
    }

    #[test]
    fn ctrl_and_alt_arrows_move_by_words() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("one two".into()));
        app.handle_event(key(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(app.editor.wrapped(80).cursor_column, 4);
        app.handle_event(key(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(app.editor.wrapped(80).cursor_column, 7);
        app.handle_event(key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.editor.wrapped(80).cursor_column, 4);
        app.handle_event(key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(app.editor.wrapped(80).cursor_column, 7);
        app.handle_event(key(KeyCode::Right, KeyModifiers::ALT));
        app.handle_event(key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.editor.text(), "one ");
    }

    #[test]
    fn escape_toggles_tree_view() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        session
            .append_message(ChatItem::User("inspect the tree".into()))
            .unwrap();
        let mut app = App::new("qw".into());
        app.install_session(session);

        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tree_view.is_some());
        assert!(!app.should_quit());
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tree_view.is_none());
        assert!(!app.should_quit());
    }

    #[test]
    fn escape_with_no_session_entries_does_not_quit() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.tree_view.is_none());
        assert!(!app.should_quit());
        assert!(app.chat.iter().any(|item| {
            matches!(item, ChatItem::System { body, .. } if body == "No session entries to show.")
        }));
    }
}
