//! Background subagents: independent agent threads with a shared workspace and
//! per-agent mailboxes, modeled after Codex's V2 multi-agent tools.
//!
//! The parent and child agents communicate through model-visible context
//! messages. A child's final response is queued to its parent's mailbox and
//! delivered as a `ChatItem::Context` on the next model request. Persisted
//! sessions keep a team manifest and child transcripts beside the session file.

use std::collections::{HashMap, VecDeque};
use std::fmt::Debug;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::chat::{ChatItem, Timing};
use crate::providers::{self, ChatMessage, ModelChoice, RequestOptions, ToolSpec, Usage};
use crate::tools::{RunTools, ToolEnvironment, ToolResult, parse_action, parse_args};

pub const ROOT: &str = "root";
pub(crate) const DEFAULT_MAX_RUNNING_AGENTS: usize = 5;
const MAX_TASK_NAME_CHARS: usize = 32;
const MAX_PATH_CHARS: usize = 128;
const MAX_MESSAGE_CHARS: usize = 12_000;
const DEFAULT_WAIT_TIMEOUT_MS: i64 = 30_000;
const MIN_WAIT_TIMEOUT_MS: i64 = 10_000;
const MAX_WAIT_TIMEOUT_MS: i64 = 3_600_000;
const SUMMARY_LINES: &str = "... (truncated)";

pub(crate) const AGENT_TOOL: &str = "agent";
const AGENT_ACTIONS: [&str; 5] = ["spawn", "message", "wait", "list", "stop"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum AgentState {
    Running,
    Idle,
    Stopped,
    Failed,
}

impl AgentState {
    fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentActivity {
    Working,
    Thinking,
    Tool,
}

impl AgentActivity {
    fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Thinking => "thinking",
            Self::Tool => "in tool call",
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveTool {
    slot: usize,
    name: String,
    arguments: String,
    started_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum IncomingKind {
    Message,
    Completion { failed: bool },
}

impl IncomingKind {
    fn message_type(self) -> &'static str {
        match self {
            Self::Message => "MESSAGE",
            Self::Completion { .. } => "FINAL_ANSWER",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Incoming {
    from: String,
    kind: IncomingKind,
    text: String,
}

#[derive(Debug, Default)]
struct Mailbox {
    entries: VecDeque<Incoming>,
    version: u64,
}

#[derive(Debug)]
struct AgentRecord {
    id: String,
    path: String,
    parent: String,
    task: String,
    state: AgentState,
    activity: AgentActivity,
    active_tools: Vec<ActiveTool>,
    model: ModelChoice,
    thinking_level: String,
    cwd: PathBuf,
    data_dir: PathBuf,
    config_dir: PathBuf,
    session_id: String,
    conversation: Vec<ChatMessage>,
    turns: u64,
    elapsed: Duration,
    active_since: Option<Instant>,
    usage: Usage,
    cost_usd: f64,
    last_result: Option<String>,
    last_error: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
}

impl AgentRecord {
    fn elapsed_now(&self) -> Duration {
        self.elapsed
            + self
                .active_since
                .map_or(Duration::ZERO, |started| started.elapsed())
    }

    fn waiting(&self) -> bool {
        self.active_tools.iter().any(|tool| {
            tool_action(&tool.arguments).is_some_and(|action| match tool.name.as_str() {
                AGENT_TOOL => action == "wait",
                crate::processes::BACKGROUND_TOOL => action == "await",
                _ => false,
            })
        })
    }

    fn display_state(&self) -> &'static str {
        match self.state {
            AgentState::Running if self.waiting() => "waiting",
            AgentState::Running => self.activity.label(),
            AgentState::Idle => "idle",
            AgentState::Stopped => "stopped",
            AgentState::Failed => "failed",
        }
    }
}

#[derive(Debug)]
struct HubState {
    closed: bool,
    root_running: bool,
    root_active_tools: Vec<ActiveTool>,
    agents: Vec<AgentRecord>,
    mailboxes: HashMap<String, Mailbox>,
    next_agent_id: u64,
    next_message: u64,
    total_cost_usd: f64,
    cost_accounted_usd: f64,
    tps_events: VecDeque<(Instant, f64)>,
}

impl HubState {
    fn new() -> Self {
        let mut mailboxes = HashMap::new();
        mailboxes.insert(ROOT.to_owned(), Mailbox::default());
        Self {
            closed: false,
            root_running: false,
            root_active_tools: Vec::new(),
            agents: Vec::new(),
            mailboxes,
            next_agent_id: 0,
            next_message: 0,
            total_cost_usd: 0.0,
            cost_accounted_usd: 0.0,
            tps_events: VecDeque::new(),
        }
    }

    fn agent_index(&self, path: &str) -> Option<usize> {
        self.agents.iter().position(|record| record.path == path)
    }

    fn running_children(&self) -> usize {
        self.agents
            .iter()
            .filter(|record| record.state == AgentState::Running)
            .count()
    }

    fn running_agents(&self) -> usize {
        self.running_children()
    }

    fn enqueue(&mut self, recipient: &str, incoming: Incoming) -> bool {
        let Some(mailbox) = self.mailboxes.get_mut(recipient) else {
            return false;
        };
        self.next_message = self.next_message.wrapping_add(1);
        mailbox.entries.push_back(incoming);
        mailbox.version = mailbox.version.wrapping_add(1);
        true
    }

    fn mailbox_entries(&self, recipient: &str) -> Option<&Mailbox> {
        self.mailboxes.get(recipient)
    }
}

const TEAM_VERSION: u32 = 1;

#[derive(Debug, Clone)]
struct TeamStore {
    dir: PathBuf,
    tree_id: String,
    owner_session_id: String,
}

impl TeamStore {
    fn new(dir: &Path, tree_id: &str, owner_session_id: &str) -> Self {
        Self {
            dir: dir.to_owned(),
            tree_id: tree_id.to_owned(),
            owner_session_id: owner_session_id.to_owned(),
        }
    }

    fn manifest_path(&self) -> PathBuf {
        self.dir.join(format!("{}.manifest.json", self.tree_id))
    }

    fn transcript_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}.{id}.jsonl", self.tree_id))
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TeamManifest {
    version: u32,
    tree_id: String,
    owner_session_id: String,
    #[serde(default)]
    next_agent_id: u64,
    #[serde(default)]
    next_message: u64,
    #[serde(default)]
    total_cost_usd: f64,
    #[serde(default)]
    cost_accounted_usd: f64,
    #[serde(default)]
    agents: Vec<StoredAgent>,
    #[serde(default)]
    mailboxes: HashMap<String, Vec<Incoming>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredAgent {
    id: String,
    path: String,
    parent: String,
    task: String,
    state: AgentState,
    model: ModelChoice,
    thinking_level: String,
    cwd: String,
    #[serde(default)]
    data_dir: String,
    #[serde(default)]
    config_dir: String,
    session_id: String,
    #[serde(default)]
    turns: u64,
    #[serde(default)]
    elapsed_ms: u64,
    #[serde(default)]
    usage: Usage,
    #[serde(default)]
    cost_usd: f64,
    #[serde(default)]
    last_result: Option<String>,
    #[serde(default)]
    last_error: Option<String>,
}

#[derive(Debug)]
struct Inner {
    state: Mutex<HubState>,
    changed: Condvar,
    executor: Arc<dyn TurnExecutor>,
    store: Option<TeamStore>,
    processes: crate::processes::ProcessHub,
    max_subagents: AtomicUsize,
}

/// Cloneable handle shared by the app, the parent harness worker, and every
/// child agent thread.
#[derive(Debug, Clone)]
pub struct SubagentHub {
    inner: Arc<Inner>,
}

impl Default for SubagentHub {
    fn default() -> Self {
        Self::new()
    }
}

/// A model-facing context message delivered to an agent, paired with the
/// concise visible notice shown in the main chat.
#[derive(Debug, Clone)]
pub(crate) struct Delivered {
    pub(crate) context: String,
    pub(crate) notice: ChatItem,
}

impl SubagentHub {
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_MAX_RUNNING_AGENTS,
            crate::processes::DEFAULT_MAX_PROCESSES,
        )
    }

    pub fn with_limits(max_subagents: usize, max_async_processes: usize) -> Self {
        Self::with_executor_and_limits(Arc::new(ModelExecutor), max_subagents, max_async_processes)
    }

    #[cfg(test)]
    pub(crate) fn with_executor(executor: Arc<dyn TurnExecutor>) -> Self {
        Self::with_executor_and_limits(
            executor,
            DEFAULT_MAX_RUNNING_AGENTS,
            crate::processes::DEFAULT_MAX_PROCESSES,
        )
    }

    fn with_executor_and_limits(
        executor: Arc<dyn TurnExecutor>,
        max_subagents: usize,
        max_async_processes: usize,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(HubState::new()),
                changed: Condvar::new(),
                executor,
                store: None,
                processes: crate::processes::ProcessHub::with_max_processes(max_async_processes),
                max_subagents: AtomicUsize::new(max_subagents),
            }),
        }
    }

    pub(crate) fn open(
        session_dir: &Path,
        tree_id: &str,
        owner_session_id: &str,
    ) -> anyhow::Result<Self> {
        Self::open_with_executor(
            session_dir,
            tree_id,
            owner_session_id,
            Arc::new(ModelExecutor),
        )
    }

    pub(crate) fn open_with_executor(
        session_dir: &Path,
        tree_id: &str,
        owner_session_id: &str,
        executor: Arc<dyn TurnExecutor>,
    ) -> anyhow::Result<Self> {
        let mut store = TeamStore::new(session_dir, tree_id, owner_session_id);
        let state = match read_manifest(&store)? {
            Some(mut manifest) => {
                if manifest.owner_session_id != owner_session_id {
                    store = clone_tree_store(&store, owner_session_id)?;
                    manifest = read_manifest(&store)?.context("missing cloned team manifest")?;
                }
                load_state(&store, manifest)?
            }
            None => HubState::new(),
        };
        let hub = Self {
            inner: Arc::new(Inner {
                state: Mutex::new(state),
                changed: Condvar::new(),
                executor,
                store: Some(store),
                processes: crate::processes::ProcessHub::new(),
                max_subagents: AtomicUsize::new(DEFAULT_MAX_RUNNING_AGENTS),
            }),
        };
        {
            let state = hub.lock();
            hub.persist_manifest_locked(&state);
        }
        Ok(hub)
    }

    pub(crate) fn set_limits(&self, max_subagents: usize, max_async_processes: usize) {
        self.inner
            .max_subagents
            .store(max_subagents, Ordering::Relaxed);
        self.inner.processes.set_max_processes(max_async_processes);
    }

    pub fn max_subagents(&self) -> usize {
        self.inner.max_subagents.load(Ordering::Relaxed)
    }

    pub(crate) fn tree_id(&self) -> Option<String> {
        self.inner.store.as_ref().map(|store| store.tree_id.clone())
    }

    /// Background shell processes shared by the root agent and every child.
    pub(crate) fn processes(&self) -> crate::processes::ProcessHub {
        self.inner.processes.clone()
    }

    pub(crate) fn accounted_cost_usd(&self) -> f64 {
        self.lock().cost_accounted_usd
    }

    pub(crate) fn mark_cost_accounted(&self, accounted: f64) {
        let mut state = self.lock();
        if state.cost_accounted_usd == accounted {
            return;
        }
        state.cost_accounted_usd = accounted;
        self.persist_manifest_locked(&state);
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn running_count(&self) -> usize {
        let state = self.lock();
        if state.closed {
            return 0;
        }
        state.running_children()
    }

    pub fn total_cost_usd(&self) -> f64 {
        self.lock().total_cost_usd
    }

    /// Token delta from a child stream or a provider-reported correction.
    pub(crate) fn record_tps_chars(&self, chars: usize, at: Instant) {
        let tokens = crate::tps::estimated_tokens(chars);
        if tokens > 0.0 {
            self.push_tps_event(tokens, at);
        }
    }

    pub(crate) fn record_tps_usage(&self, output_tokens: u64, estimated_chars: usize, at: Instant) {
        if output_tokens == 0 {
            return;
        }
        let delta = output_tokens as f64 - crate::tps::estimated_tokens(estimated_chars);
        if delta != 0.0 {
            self.push_tps_event(delta, at);
        }
    }

    fn push_tps_event(&self, tokens: f64, at: Instant) {
        let mut state = self.lock();
        if !state.closed {
            state.tps_events.push_back((at, tokens));
        }
    }

    pub(crate) fn take_tps_events(&self) -> Vec<(Instant, f64)> {
        self.lock().tps_events.drain(..).collect()
    }

    /// Drain an agent's mailbox into model-visible context and UI notices.
    pub(crate) fn take_delivered(&self, recipient: &str) -> Vec<Delivered> {
        let mut state = self.lock();
        let Some(mailbox) = state.mailboxes.get_mut(recipient) else {
            return Vec::new();
        };
        let entries: Vec<_> = mailbox.entries.drain(..).collect();
        if entries.is_empty() {
            return Vec::new();
        }
        drop(state);
        entries
            .into_iter()
            .map(|incoming| Delivered {
                context: format_context(recipient, &incoming),
                notice: delivery_notice(&incoming),
            })
            .collect()
    }

    fn set_root_running(&self, running: bool) {
        let mut state = self.lock();
        if !state.closed {
            state.root_running = running;
            if !running {
                state.root_active_tools.clear();
            }
        }
    }

    pub(crate) fn root_tool_started(&self, slot: usize, call: &providers::ToolCall) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        state.root_active_tools.push(ActiveTool {
            slot,
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            started_at: Instant::now(),
        });
    }

    pub(crate) fn root_tool_finished(&self, slot: usize) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        state.root_active_tools.retain(|tool| tool.slot != slot);
    }

    /// Number of foreground `bash` tool calls currently running across the root
    /// and all subagents.
    pub(crate) fn running_bash_count(&self) -> usize {
        let state = self.lock();
        if state.closed {
            return 0;
        }
        let root = state
            .root_active_tools
            .iter()
            .filter(|tool| tool.name == "bash")
            .count();
        let agents = state
            .agents
            .iter()
            .flat_map(|record| record.active_tools.iter())
            .filter(|tool| tool.name == "bash")
            .count();
        root + agents
    }

    fn set_activity(&self, path: &str, activity: AgentActivity) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        if let Some(index) = state.agent_index(path) {
            state.agents[index].activity = activity;
        }
    }

    fn tool_started(&self, path: &str, slot: usize, call: &providers::ToolCall) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        if let Some(index) = state.agent_index(path) {
            state.agents[index].active_tools.push(ActiveTool {
                slot,
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                started_at: Instant::now(),
            });
        }
    }

    fn tool_finished(&self, path: &str, slot: usize) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        if let Some(index) = state.agent_index(path) {
            state.agents[index]
                .active_tools
                .retain(|tool| tool.slot != slot);
        }
    }

    /// Stop all running agents and discard team state. Running provider
    /// requests observe cancellation at their next checkpoint.
    pub(crate) fn shutdown(&self) {
        self.inner.processes.shutdown();
        let mut state = self.lock();
        if state.closed {
            return;
        }
        for record in &mut state.agents {
            if let Some(cancel) = &record.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            if record.state == AgentState::Running {
                record.elapsed += record
                    .active_since
                    .take()
                    .map_or(Duration::ZERO, |started| started.elapsed());
                record.state = AgentState::Stopped;
                record.active_tools.clear();
                record.cancel = None;
                if record.last_error.is_none() {
                    record.last_error = Some("Turn stopped when the team closed.".into());
                }
            }
        }
        for record in &state.agents {
            self.write_transcript_for(record);
        }
        self.persist_manifest_locked(&state);
        state.closed = true;
        state.agents.clear();
        state.mailboxes.clear();
        state.root_running = false;
        state.root_active_tools.clear();
        state.total_cost_usd = 0.0;
        state.tps_events.clear();
        drop(state);
        self.inner.changed.notify_all();
    }

    fn spawn(
        &self,
        surface: &AgentSurface,
        environment: &ToolEnvironment<'_>,
        request: SpawnRequest,
    ) -> Result<String, String> {
        let path = spawn_path(&surface.path, &request.task_name)?;
        let message = request.message.trim();
        if message.is_empty() {
            return Err("Empty message can't be sent to an agent".into());
        }
        let model = resolve_model(
            &surface.model,
            request.model.as_deref(),
            environment.data_dir,
        )?;
        let thinking_level = resolve_thinking_level(
            &model,
            request.thinking_level.as_deref(),
            &surface.thinking_level,
        )?;
        let mut history = if request.fork_history {
            let same_model =
                model.provider == surface.model.provider && model.id == surface.model.id;
            fork_conversation(environment.conversation, same_model)
        } else {
            Vec::new()
        };
        let mut state = self.lock();
        if state.closed {
            return Err("Subagents are no longer available.".into());
        }
        if state.agent_index(&path).is_some() {
            return Err(format!(
                "Agent {path} already exists. Use agent action `message` to reuse it."
            ));
        }
        let max_subagents = self.max_subagents();
        if state.running_agents() >= max_subagents {
            return Err(format!(
                "No free subagent slots ({max_subagents} agents are already running). Wait for one to finish or stop one."
            ));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let agent_id = format!("agent-{}", state.next_agent_id);
        state.next_agent_id = state
            .next_agent_id
            .checked_add(1)
            .ok_or("Agent ID space exhausted")?;
        // A message may arrive before the worker takes the lock. It must
        // follow the original assignment, just as in the saved transcript.
        history.push(ChatMessage::user(message.to_owned()));
        let record = AgentRecord {
            id: agent_id,
            path: path.clone(),
            parent: surface.path.clone(),
            task: message.to_owned(),
            state: AgentState::Running,
            activity: AgentActivity::Working,
            active_tools: Vec::new(),
            model,
            thinking_level,
            cwd: environment.cwd.to_owned(),
            data_dir: environment.data_dir.to_owned(),
            config_dir: environment.config_dir.to_owned(),
            session_id: environment.session_id.to_owned(),
            conversation: history.clone(),
            turns: 0,
            elapsed: Duration::ZERO,
            active_since: Some(Instant::now()),
            usage: Usage::default(),
            cost_usd: 0.0,
            last_result: None,
            last_error: None,
            cancel: Some(Arc::clone(&cancel)),
        };
        state.agents.push(record);
        state.mailboxes.insert(path.clone(), Mailbox::default());
        let hub = self.clone();
        let thread_path = path.clone();
        let result = std::thread::Builder::new()
            .name(format!("qw-{}", thread_path.replace('/', "-")))
            .spawn(move || {
                hub.run_worker_thread(thread_path, history);
            });
        if let Err(error) = result {
            state.agents.retain(|record| record.path != path);
            state.mailboxes.remove(&path);
            return Err(format!("could not start subagent: {error}"));
        }
        if let Some(record) = state.agents.last() {
            self.write_transcript_for(record);
        }
        self.persist_manifest_locked(&state);
        drop(state);
        self.inner.changed.notify_all();
        Ok(path)
    }

    fn send_message(
        &self,
        caller: &str,
        target: &str,
        message: &str,
    ) -> Result<(String, AgentState), String> {
        let message = message.trim();
        if message.is_empty() {
            return Err("Empty message can't be sent to an agent".into());
        }
        let mut state = self.lock();
        let target = resolve_target(&state, caller, target)?;
        if target == ROOT {
            let status = if state.root_running {
                AgentState::Running
            } else {
                AgentState::Idle
            };
            if !state.enqueue(
                &target,
                Incoming {
                    from: caller.to_owned(),
                    kind: IncomingKind::Message,
                    text: message.to_owned(),
                },
            ) {
                return Err(format!("Agent {target} was not found."));
            }
            self.persist_manifest_locked(&state);
            drop(state);
            self.inner.changed.notify_all();
            return Ok((target, status));
        }
        let Some(index) = state.agent_index(&target) else {
            return Err(format!("Agent {target} was not found."));
        };
        let was_running = state.agents[index].state == AgentState::Running;
        let max_subagents = self.max_subagents();
        if !was_running && state.running_agents() >= max_subagents {
            return Err(format!(
                "No free subagent slots ({max_subagents} agents are already running). Wait for one to finish or stop one."
            ));
        }
        if !state.enqueue(
            &target,
            Incoming {
                from: caller.to_owned(),
                kind: IncomingKind::Message,
                text: message.to_owned(),
            },
        ) {
            return Err(format!("Agent {target} was not found."));
        }
        if !was_running && !self.start_continuation_locked(&mut state, &target) {
            if let Some(mailbox) = state.mailboxes.get_mut(&target) {
                mailbox.entries.pop_back();
            }
            return Err(format!("could not start subagent {target}"));
        }
        self.persist_manifest_locked(&state);
        let status = AgentState::Running;
        drop(state);
        self.inner.changed.notify_all();
        Ok((target, status))
    }

    fn stop(&self, caller: &str, target: &str) -> Result<AgentState, String> {
        let state = self.lock();
        let target = resolve_target(&state, caller, target)?;
        if target == ROOT {
            return Err("The root agent cannot be stopped from a subagent tool.".into());
        }
        let Some(index) = state.agent_index(&target) else {
            return Err(format!("Agent {target} was not found."));
        };
        let previous = state.agents[index].state;
        if previous == AgentState::Running
            && let Some(cancel) = &state.agents[index].cancel
        {
            cancel.store(true, Ordering::Relaxed);
        }
        drop(state);
        self.inner.changed.notify_all();
        Ok(previous)
    }

    fn list_agents(&self, caller: &str, path_prefix: Option<&str>) -> Value {
        let state = self.lock();
        let prefix = path_prefix
            .filter(|prefix| !prefix.trim().is_empty())
            .map(|prefix| {
                let normalized = normalize_path_reference(prefix);
                if prefix.trim().starts_with('/')
                    || prefix.trim() == ROOT
                    || prefix.trim().starts_with("root/")
                {
                    normalized
                } else {
                    join_relative(caller, &normalized)
                }
            });
        let matches = |path: &str| {
            prefix
                .as_deref()
                .is_none_or(|prefix| path.starts_with(prefix))
        };
        let mut agents = Vec::new();
        if matches(ROOT) {
            agents.push(json!({
                "agent_name": ROOT,
                "agent_status": if state.root_running { "running" } else { "idle" },
            }));
        }
        for record in &state.agents {
            if matches(&record.path) {
                agents.push(json!({
                    "agent_name": record.path,
                    "agent_status": record.state.label(),
                }));
            }
        }
        json!({ "agents": agents })
    }

    fn wait_mailbox(
        &self,
        caller: &str,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<(bool, Vec<Incoming>), String> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if state.closed {
                return Err("Subagents were shut down.".into());
            }
            if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
                return Err("Wait was cancelled.".into());
            }
            let Some(mailbox) = state.mailbox_entries(caller) else {
                return Err(format!("Agent {caller} has no mailbox."));
            };
            if !mailbox.entries.is_empty() {
                return Ok((false, mailbox.entries.iter().cloned().collect()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok((true, Vec::new()));
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            let (next, _) = self
                .inner
                .changed
                .wait_timeout(state, wait)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }

    #[cfg(test)]
    pub(crate) fn status_text(&self) -> String {
        let state = self.lock();
        let root_pending = state
            .mailbox_entries(ROOT)
            .map_or(0, |mailbox| mailbox.entries.len());
        if state.agents.is_empty() && root_pending == 0 {
            return "No subagents.".to_owned();
        }
        let running = state.running_children();
        let idle = state
            .agents
            .iter()
            .filter(|record| record.state == AgentState::Idle)
            .count();
        let stopped = state
            .agents
            .iter()
            .filter(|record| record.state == AgentState::Stopped)
            .count();
        let failed = state
            .agents
            .iter()
            .filter(|record| record.state == AgentState::Failed)
            .count();
        let active = state.running_agents();
        let max_subagents = self.max_subagents();
        let mut lines = vec![format!(
            "{running} running, {idle} idle, {stopped} stopped, {failed} failed ({active}/{max_subagents} slots in use)"
        )];
        for record in &state.agents {
            let pending = state
                .mailbox_entries(&record.path)
                .map_or(0, |mailbox| mailbox.entries.len());
            lines.push(format!(
                "{}  {}  {}  {} turn{}  {}/{}  thinking={}  ${:.4}  inbox={pending}",
                record.path,
                record.state.label(),
                crate::blocks::format_duration(record.elapsed_now()),
                record.turns,
                if record.turns == 1 { "" } else { "s" },
                record.model.provider,
                record.model.id,
                record.thinking_level,
                record.cost_usd,
            ));
            lines.push(format!("  task: {}", preview_line(&record.task, 120)));
            if let Some(error) = &record.last_error {
                lines.push(format!("  error: {}", preview_line(error, 120)));
            } else if let Some(result) = &record.last_result {
                lines.push(format!("  result: {}", preview_line(result, 120)));
            }
        }
        if root_pending > 0 {
            lines.push(format!(
                "main inbox: {root_pending} pending update{}",
                if root_pending == 1 { "" } else { "s" }
            ));
        }
        lines.join("\n")
    }

    /// Unified `/ps` listing: background processes at the top, then the
    /// subagent tree with each agent's active tools, processes, and children.
    pub(crate) fn process_status_text(&self) -> String {
        let state = self.lock();
        let view = self.inner.processes.status_view();
        let mut lines = Vec::new();
        let root_processes = view
            .processes
            .iter()
            .filter(|process| process.owner == ROOT)
            .map(|process| process_status_line(process, ""))
            .collect::<Vec<_>>();
        if !root_processes.is_empty() {
            lines.extend(root_processes);
            lines.push(String::new());
        }
        let mut agent_lines = Vec::new();
        let mut visited = Vec::new();
        self.append_agent_tree(&state, ROOT, 0, &view, &mut agent_lines, &mut visited);
        if !agent_lines.is_empty() {
            lines.extend(agent_lines);
            lines.push(String::new());
        }
        lines.push(format!(
            "& ({}/{}) {} running, {} exited, {} stopped, {} timed out, {} failed",
            view.running,
            view.max,
            view.running,
            view.exited,
            view.stopped,
            view.timed_out,
            view.failed
        ));
        let running = state.running_children();
        let idle = state
            .agents
            .iter()
            .filter(|record| record.state == AgentState::Idle)
            .count();
        let stopped = state
            .agents
            .iter()
            .filter(|record| record.state == AgentState::Stopped)
            .count();
        let failed = state
            .agents
            .iter()
            .filter(|record| record.state == AgentState::Failed)
            .count();
        let active = state.running_agents();
        let max_subagents = self.max_subagents();
        lines.push(format!(
            "> ({}/{}) {} running, {} idle, {} stopped, {} failed",
            active, max_subagents, running, idle, stopped, failed
        ));
        lines.join("\n")
    }

    fn append_agent_tree(
        &self,
        state: &HubState,
        parent: &str,
        depth: usize,
        view: &crate::processes::ProcessStatusView,
        lines: &mut Vec<String>,
        visited: &mut Vec<String>,
    ) {
        let indent = "  ".repeat(depth);
        let child_indent = "  ".repeat(depth + 1);
        for record in state.agents.iter().filter(|record| record.parent == parent) {
            if visited.iter().any(|path| path == &record.path) {
                continue;
            }
            visited.push(record.path.clone());
            lines.push(format!(
                "{indent}>{} {} {} {} turn{} ${:.3}",
                record.path,
                record.display_state(),
                crate::blocks::format_duration(record.elapsed_now()),
                record.turns,
                if record.turns == 1 { "" } else { "s" },
                record.cost_usd,
            ));
            for tool in &record.active_tools {
                if tool.name == AGENT_TOOL || tool.name == crate::processes::BACKGROUND_TOOL {
                    continue;
                }
                let time =
                    elapsed_with_budget(tool.started_at.elapsed(), tool_budget(&tool.arguments));
                lines.push(format!("{child_indent}${} running {time}", tool.name));
            }
            for process in view
                .processes
                .iter()
                .filter(|process| process.owner == record.path)
            {
                lines.push(process_status_line(process, &child_indent));
            }
            self.append_agent_tree(state, &record.path, depth + 1, view, lines, visited);
        }
    }

    fn run_worker_thread(&self, path: String, mut history: Vec<ChatMessage>) {
        while let Some((task, cancel)) = self.prepare_task(&path, history) {
            let outcome = self.inner.executor.run(task, self.clone(), cancel);
            let Some(next_history) = self.finish_turn(&path, outcome) else {
                return;
            };
            history = next_history;
        }
    }

    fn prepare_task(
        &self,
        path: &str,
        history: Vec<ChatMessage>,
    ) -> Option<(TurnTask, Arc<AtomicBool>)> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        let index = state.agent_index(path)?;
        let cancel = state.agents[index].cancel.clone()?;
        let mut messages = history;
        // A stop can arrive before the worker first takes the lock. Leave the
        // mailbox intact for a fresh turn instead of feeding it a cancelled one.
        if !cancel.load(Ordering::Relaxed)
            && let Some(mailbox) = state.mailboxes.get_mut(path)
        {
            for incoming in mailbox.entries.drain(..) {
                messages.push(ChatMessage::user(format_context(path, &incoming)));
            }
        }
        let record = &state.agents[index];
        let model_label = record.model.clone();
        let thinking_level = record.thinking_level.clone();
        let cwd = record.cwd.clone();
        let data_dir = record.data_dir.clone();
        let config_dir = record.config_dir.clone();
        let session_id = record.session_id.clone();
        let system_prompt = crate::system_prompt::with_preamble(
            &subagent_preamble(path),
            &crate::system_prompt::build(&cwd, &data_dir),
        );
        let task = TurnTask {
            path: path.to_owned(),
            model: model_label,
            thinking_level,
            system_prompt,
            cwd,
            data_dir,
            config_dir,
            session_id,
            messages,
        };
        let record = &mut state.agents[index];
        record.activity = AgentActivity::Working;
        record.active_tools.clear();
        record.conversation = task.messages.clone();
        self.write_transcript_for(record);
        self.persist_manifest_locked(&state);
        Some((task, cancel))
    }

    /// Start a queued continuation for an agent that already has wake-worthy
    /// mail. The caller has checked that the agent is not running.
    fn start_continuation_locked(&self, state: &mut HubState, path: &str) -> bool {
        let Some(index) = state.agent_index(path) else {
            return false;
        };
        if state.agents[index].state == AgentState::Running {
            return false;
        }
        let has_mail = state
            .mailbox_entries(path)
            .is_some_and(|mailbox| !mailbox.entries.is_empty());
        if !has_mail || state.running_agents() >= self.max_subagents() {
            return false;
        }
        let previous_state = state.agents[index].state;
        let previous_result = state.agents[index].last_result.clone();
        let previous_error = state.agents[index].last_error.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let record = &mut state.agents[index];
            record.state = AgentState::Running;
            record.activity = AgentActivity::Working;
            record.active_tools.clear();
            record.active_since = Some(Instant::now());
            record.cancel = Some(Arc::clone(&cancel));
            record.last_result = None;
            record.last_error = None;
        }
        let history_for_thread = state.agents[index].conversation.clone();
        let hub = self.clone();
        let target = path.to_owned();
        let path_for_thread = target.clone();
        let result = std::thread::Builder::new()
            .name(format!("qw-{}", path_for_thread.replace('/', "-")))
            .spawn(move || {
                hub.run_worker_thread(target, history_for_thread);
            });
        if let Err(error) = result {
            if let Some(record) = state.agents.get_mut(index) {
                record.state = previous_state;
                record.last_result = previous_result;
                record.last_error = previous_error;
                record.active_since = None;
                record.cancel = None;
            }
            let _ = error;
            return false;
        }
        self.persist_manifest_locked(state);
        true
    }

    fn finish_turn(&self, path: &str, mut outcome: TurnOutcome) -> Option<Vec<ChatMessage>> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        let index = state.agent_index(path)?;
        // A provider may return a late error or answer after stop was accepted.
        // Commit the stop under the same lock as stop(), retaining usage but
        // never waking the parent or continuing on the cancelled token.
        if state.agents[index]
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
        {
            outcome.end = TurnEnd::Stopped;
        }
        let completed = matches!(&outcome.end, TurnEnd::Completed(_));
        let has_pending_mail = state
            .mailbox_entries(path)
            .is_some_and(|mailbox| !mailbox.entries.is_empty());
        let continue_with_pending = completed && has_pending_mail;
        if continue_with_pending {
            let record = &mut state.agents[index];
            record.elapsed += record
                .active_since
                .take()
                .map_or(Duration::ZERO, |started| started.elapsed());
            record.conversation = outcome.messages.clone();
            record.usage = add_usage(record.usage, outcome.usage);
            let cost = outcome.usage.cost_usd(&record.model);
            record.cost_usd += cost;
            record.turns = record.turns.saturating_add(1);
            record.activity = AgentActivity::Working;
            record.active_tools.clear();
            record.active_since = Some(Instant::now());
            state.total_cost_usd += cost;
            self.write_transcript_for(&state.agents[index]);
            self.persist_manifest_locked(&state);
            drop(state);
            self.inner.changed.notify_all();
            return Some(outcome.messages);
        }
        let restart_self = !completed && has_pending_mail;
        let (parent, cost, notice_incoming) = {
            let record = &mut state.agents[index];
            record.elapsed += record
                .active_since
                .take()
                .map_or(Duration::ZERO, |started| started.elapsed());
            record.conversation = outcome.messages;
            record.usage = add_usage(record.usage, outcome.usage);
            let cost = outcome.usage.cost_usd(&record.model);
            record.cost_usd += cost;
            record.turns = record.turns.saturating_add(1);
            record.cancel = None;
            record.active_tools.clear();
            let parent = record.parent.clone();
            let path = record.path.clone();
            let incoming = match outcome.end {
                TurnEnd::Completed(result) => {
                    record.state = AgentState::Idle;
                    record.last_result = Some(result.clone());
                    record.last_error = None;
                    Some(Incoming {
                        from: path.clone(),
                        kind: IncomingKind::Completion { failed: false },
                        text: limit_text(&result, MAX_MESSAGE_CHARS),
                    })
                }
                TurnEnd::Failed(error) => {
                    record.state = AgentState::Failed;
                    record.last_result = None;
                    record.last_error = Some(error.clone());
                    let payload = format!(
                        "Agent errored: {}\n\nThis agent's turn failed. If you still need this agent, use the available collaboration tools to give it another task.",
                        limit_text(&error, MAX_MESSAGE_CHARS)
                    );
                    Some(Incoming {
                        from: path.clone(),
                        kind: IncomingKind::Completion { failed: true },
                        text: payload,
                    })
                }
                TurnEnd::Stopped => {
                    record.state = AgentState::Stopped;
                    record.last_error = Some("Turn stopped.".into());
                    None
                }
            };
            (parent, cost, incoming)
        };
        state.total_cost_usd += cost;
        self.write_transcript_for(&state.agents[index]);
        let notified_parent = notice_incoming.is_some();
        if let Some(incoming) = notice_incoming {
            state.enqueue(&parent, incoming);
        }
        if restart_self {
            self.start_continuation_locked(&mut state, path);
        }
        if notified_parent && parent != ROOT {
            let parent_idle = state
                .agents
                .iter()
                .any(|record| record.path == parent && record.state == AgentState::Idle);
            if parent_idle {
                self.start_continuation_locked(&mut state, &parent);
            }
        }
        self.persist_manifest_locked(&state);
        drop(state);
        self.inner.changed.notify_all();
        None
    }
}

impl SubagentHub {
    fn write_transcript_for(&self, record: &AgentRecord) {
        let Some(store) = &self.inner.store else {
            return;
        };
        let mut bytes = Vec::new();
        for message in &record.conversation {
            if let Ok(line) = serde_json::to_vec(message) {
                bytes.extend_from_slice(&line);
                bytes.push(b'\n');
            }
        }
        let _ = write_atomic(&store.transcript_path(&record.id), &bytes);
    }

    fn persist_manifest_locked(&self, state: &HubState) {
        let Some(store) = &self.inner.store else {
            return;
        };
        let manifest = TeamManifest {
            version: TEAM_VERSION,
            tree_id: store.tree_id.clone(),
            owner_session_id: store.owner_session_id.clone(),
            next_agent_id: state.next_agent_id,
            next_message: state.next_message,
            total_cost_usd: state.total_cost_usd,
            cost_accounted_usd: state.cost_accounted_usd,
            agents: state.agents.iter().map(AgentRecord::stored).collect(),
            mailboxes: state
                .mailboxes
                .iter()
                .filter(|(_, mailbox)| !mailbox.entries.is_empty())
                .map(|(recipient, mailbox)| {
                    (recipient.clone(), mailbox.entries.iter().cloned().collect())
                })
                .collect(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
            let _ = write_atomic(&store.manifest_path(), &bytes);
        }
    }

    /// Save the latest provider-neutral conversation checkpoint for crash/switch safety.
    fn checkpoint_conversation(&self, path: &str, messages: &[ChatMessage]) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let Some(index) = state.agent_index(path) else {
            return;
        };
        state.agents[index].conversation = messages.to_vec();
        self.write_transcript_for(&state.agents[index]);
    }

    /// Drain an agent mailbox directly into its active conversation under one
    /// lock so transcript and queue removal are persisted together.
    fn deliver_mailbox_into(&self, path: &str, messages: &mut Vec<ChatMessage>) -> bool {
        let mut state = self.lock();
        if state.closed {
            return false;
        }
        let Some(index) = state.agent_index(path) else {
            return false;
        };
        if state.agents[index]
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
        {
            return false;
        }
        let entries: Vec<_> = state
            .mailboxes
            .get_mut(path)
            .map(|mailbox| mailbox.entries.drain(..).collect())
            .unwrap_or_default();
        if entries.is_empty() {
            return false;
        }
        for incoming in entries {
            messages.push(ChatMessage::user(format_context(path, &incoming)));
        }
        state.agents[index].conversation = messages.clone();
        self.write_transcript_for(&state.agents[index]);
        self.persist_manifest_locked(&state);
        true
    }
}

impl AgentRecord {
    fn stored(&self) -> StoredAgent {
        StoredAgent {
            id: self.id.clone(),
            path: self.path.clone(),
            parent: self.parent.clone(),
            task: self.task.clone(),
            state: self.state,
            model: self.model.clone(),
            thinking_level: self.thinking_level.clone(),
            cwd: self.cwd.to_string_lossy().into_owned(),
            data_dir: self.data_dir.to_string_lossy().into_owned(),
            config_dir: self.config_dir.to_string_lossy().into_owned(),
            session_id: self.session_id.clone(),
            turns: self.turns,
            elapsed_ms: self.elapsed.as_millis().min(u64::MAX as u128) as u64,
            usage: self.usage,
            cost_usd: self.cost_usd,
            last_result: self.last_result.clone(),
            last_error: self.last_error.clone(),
        }
    }
}

// Only a missing manifest represents a new team. Treating a damaged manifest
// as empty would overwrite it as soon as the session is opened.
fn read_manifest(store: &TeamStore) -> anyhow::Result<Option<TeamManifest>> {
    anyhow::ensure!(is_valid_tree_id(&store.tree_id), "invalid agent tree id");
    let path = store.manifest_path();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(
                tree_file_paths(&store.dir, &store.tree_id).is_empty(),
                "missing agent manifest {}",
                path.display()
            );
            return Ok(None);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let manifest: TeamManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid agent manifest {}", path.display()))?;
    anyhow::ensure!(
        manifest.version == TEAM_VERSION,
        "unsupported agent manifest version {}",
        manifest.version
    );
    anyhow::ensure!(
        manifest.tree_id == store.tree_id,
        "mismatched agent tree id in {}",
        path.display()
    );
    Ok(Some(manifest))
}

/// Check the staged team before deleting any of the source files.
pub(crate) fn validate_tree(dir: &Path, tree_id: &str, owner: &str) -> anyhow::Result<()> {
    let store = TeamStore::new(dir, tree_id, owner);
    let manifest = read_manifest(&store)?.context("missing agent manifest")?;
    anyhow::ensure!(
        manifest.owner_session_id == owner,
        "agent tree {tree_id} belongs to a different session"
    );
    load_state(&store, manifest)?;
    Ok(())
}

fn load_state(store: &TeamStore, manifest: TeamManifest) -> anyhow::Result<HubState> {
    let mut state = HubState::new();
    state.next_agent_id = manifest.next_agent_id;
    state.next_message = manifest.next_message;
    state.total_cost_usd = manifest.total_cost_usd;
    state.cost_accounted_usd = manifest.cost_accounted_usd;
    let mut ids = std::collections::HashSet::new();
    for stored in manifest.agents {
        let number = agent_number(&stored.id).context("invalid agent id in manifest")?;
        anyhow::ensure!(ids.insert(number), "duplicate agent id in manifest");
        state.next_agent_id = state
            .next_agent_id
            .max(number.checked_add(1).context("agent id overflow")?);
        let conversation = load_transcript(&store.transcript_path(&stored.id))?;
        let was_running = stored.state == AgentState::Running;
        let record = AgentRecord {
            id: stored.id,
            path: stored.path,
            parent: stored.parent,
            task: stored.task,
            state: if was_running {
                AgentState::Stopped
            } else {
                stored.state
            },
            activity: AgentActivity::Working,
            active_tools: Vec::new(),
            model: stored.model,
            thinking_level: stored.thinking_level,
            cwd: PathBuf::from(stored.cwd),
            data_dir: if stored.data_dir.is_empty() {
                store.dir.clone()
            } else {
                PathBuf::from(stored.data_dir)
            },
            config_dir: if stored.config_dir.is_empty() {
                crate::config::Config::default_dir().unwrap_or_default()
            } else {
                PathBuf::from(stored.config_dir)
            },
            session_id: stored.session_id,
            conversation,
            turns: stored.turns,
            elapsed: Duration::from_millis(stored.elapsed_ms),
            active_since: None,
            usage: stored.usage,
            cost_usd: stored.cost_usd,
            last_result: stored.last_result,
            last_error: stored
                .last_error
                .or_else(|| was_running.then(|| "Turn stopped when the team closed.".into())),
            cancel: None,
        };
        state
            .mailboxes
            .insert(record.path.clone(), Mailbox::default());
        state.agents.push(record);
    }
    for (recipient, entries) in manifest.mailboxes {
        state.mailboxes.insert(
            recipient,
            Mailbox {
                entries: VecDeque::from(entries),
                version: 0,
            },
        );
    }
    Ok(state)
}

fn agent_number(id: &str) -> Option<u64> {
    id.strip_prefix("agent-")?.parse().ok()
}

fn load_transcript(path: &Path) -> anyhow::Result<Vec<ChatMessage>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read agent transcript {}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str(line).with_context(|| {
                format!(
                    "invalid agent transcript {} at line {}",
                    path.display(),
                    index + 1
                )
            })
        })
        .collect()
}

pub(crate) fn is_valid_tree_id(tree_id: &str) -> bool {
    !tree_id.is_empty()
        && tree_id.len() <= 128
        && tree_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

pub(crate) fn tree_file_paths(dir: &Path, tree_id: &str) -> Vec<PathBuf> {
    if !is_valid_tree_id(tree_id) {
        return Vec::new();
    }
    let prefix = format!("{tree_id}.");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_prefix(&prefix))
                    .is_some_and(|suffix| {
                        suffix == "manifest.json"
                            || suffix
                                .strip_suffix(".jsonl")
                                .and_then(agent_number)
                                .is_some()
                    })
        })
        .collect()
}

pub(crate) fn rewrite_tree_manifest_file(
    manifest_path: &Path,
    tree_id: &str,
    owner_session_id: &str,
) -> anyhow::Result<()> {
    let bytes = fs::read(manifest_path)?;
    let mut manifest: TeamManifest = serde_json::from_slice(&bytes)?;
    manifest.tree_id = tree_id.to_owned();
    manifest.owner_session_id = owner_session_id.to_owned();
    for agent in &mut manifest.agents {
        agent.session_id = owner_session_id.to_owned();
    }
    let updated = serde_json::to_vec_pretty(&manifest)?;
    write_atomic(manifest_path, &updated)
}

/// Copy all files belonging to `source_tree` into `target_dir` under
/// `target_tree`, rewriting manifest identity/session attribution.
pub(crate) fn clone_tree_files(
    source_dir: &Path,
    source_tree: &str,
    target_dir: &Path,
    target_tree: &str,
    owner_session_id: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(is_valid_tree_id(source_tree), "invalid source tree id");
    anyhow::ensure!(is_valid_tree_id(target_tree), "invalid target tree id");
    fs::create_dir_all(target_dir)?;
    let prefix = format!("{source_tree}.");
    let mut copied = Vec::new();
    let result = (|| -> anyhow::Result<()> {
        for source in tree_file_paths(source_dir, source_tree) {
            let Some(name) = source.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let suffix = &name[prefix.len()..];
            let target = target_dir.join(format!("{target_tree}.{suffix}"));
            fs::copy(&source, &target)?;
            copied.push(target.clone());
            if suffix == "manifest.json" {
                rewrite_tree_manifest_file(&target, target_tree, owner_session_id)?;
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        for path in copied {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }
    Ok(())
}

/// Serialized owner-only manifest for a marker whose tree has no agent state yet.
pub(crate) fn empty_manifest_bytes(
    tree_id: &str,
    owner_session_id: &str,
) -> anyhow::Result<Vec<u8>> {
    let manifest = TeamManifest {
        version: TEAM_VERSION,
        tree_id: tree_id.to_owned(),
        owner_session_id: owner_session_id.to_owned(),
        next_agent_id: 0,
        next_message: 0,
        total_cost_usd: 0.0,
        cost_accounted_usd: 0.0,
        agents: Vec::new(),
        mailboxes: HashMap::new(),
    };
    Ok(serde_json::to_vec_pretty(&manifest)?)
}

fn clone_tree_store(source: &TeamStore, owner_session_id: &str) -> anyhow::Result<TeamStore> {
    let tree_id = crate::session::new_agent_tree_id();
    let target = TeamStore::new(&source.dir, &tree_id, owner_session_id);
    clone_tree_files(
        &source.dir,
        &source.tree_id,
        &target.dir,
        &tree_id,
        owner_session_id,
    )?;
    Ok(target)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path.parent().context("path has no parent directory")?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    if let Ok(directory) = fs::File::open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

pub(crate) struct RootRunGuard {
    hub: SubagentHub,
}

impl RootRunGuard {
    pub(crate) fn new(hub: SubagentHub) -> Self {
        hub.set_root_running(true);
        Self { hub }
    }
}

impl Drop for RootRunGuard {
    fn drop(&mut self) {
        self.hub.set_root_running(false);
    }
}

#[derive(Debug)]
pub(crate) struct AgentSurface {
    pub(crate) hub: SubagentHub,
    pub(crate) path: String,
    pub(crate) model: ModelChoice,
    pub(crate) thinking_level: String,
}

impl AgentSurface {
    pub(crate) fn root(hub: SubagentHub, model: ModelChoice, thinking_level: String) -> Self {
        Self {
            hub,
            path: ROOT.to_owned(),
            model,
            thinking_level,
        }
    }
}

#[derive(Debug)]
struct SpawnRequest {
    task_name: String,
    message: String,
    fork_history: bool,
    model: Option<String>,
    thinking_level: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct TurnTask {
    pub(crate) path: String,
    pub(crate) model: ModelChoice,
    pub(crate) thinking_level: String,
    pub(crate) system_prompt: String,
    pub(crate) cwd: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) config_dir: PathBuf,
    pub(crate) session_id: String,
    pub(crate) messages: Vec<ChatMessage>,
}

#[derive(Debug)]
pub(crate) struct TurnOutcome {
    messages: Vec<ChatMessage>,
    usage: Usage,
    end: TurnEnd,
}

#[derive(Debug)]
pub(crate) enum TurnEnd {
    Completed(String),
    Failed(String),
    Stopped,
}

impl TurnOutcome {
    fn completed(messages: Vec<ChatMessage>, usage: Usage, result: String) -> Self {
        Self {
            messages,
            usage,
            end: TurnEnd::Completed(result),
        }
    }

    fn failed(messages: Vec<ChatMessage>, usage: Usage, error: String) -> Self {
        Self {
            messages,
            usage,
            end: TurnEnd::Failed(error),
        }
    }

    fn stopped(messages: Vec<ChatMessage>, usage: Usage) -> Self {
        Self {
            messages,
            usage,
            end: TurnEnd::Stopped,
        }
    }
}

pub(crate) trait TurnExecutor: Debug + Send + Sync {
    fn run(&self, task: TurnTask, hub: SubagentHub, cancel: Arc<AtomicBool>) -> TurnOutcome;
}

#[derive(Debug)]
struct ModelExecutor;

impl TurnExecutor for ModelExecutor {
    fn run(&self, task: TurnTask, hub: SubagentHub, cancel: Arc<AtomicBool>) -> TurnOutcome {
        let surface = AgentSurface {
            hub: hub.clone(),
            path: task.path.clone(),
            model: task.model.clone(),
            thinking_level: task.thinking_level.clone(),
        };
        let mut tools =
            RunTools::with_subagents(&task.data_dir, &task.config_dir, &task.cwd, surface);
        let mut messages = task.messages;
        let mut usage = Usage::default();
        let provider_session = format!("{}:{}", task.session_id, task.path);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return TurnOutcome::stopped(messages, usage);
            }
            hub.deliver_mailbox_into(&task.path, &mut messages);
            let specifications = {
                let environment = ToolEnvironment {
                    cwd: &task.cwd,
                    data_dir: &task.data_dir,
                    config_dir: &task.config_dir,
                    session_id: &task.session_id,
                    session_file: None,
                    model: &task.model.id,
                    thinking_level: &task.thinking_level,
                    conversation: &messages,
                };
                tools.specifications(&environment)
            };
            if cancel.load(Ordering::Relaxed) {
                return TurnOutcome::stopped(messages, usage);
            }
            let mut streamed_chars = 0usize;
            let stream_hub = hub.clone();
            let stream_path = task.path.clone();
            hub.set_activity(&task.path, AgentActivity::Working);
            let completion = providers::complete_streaming_with_options(
                &task.data_dir,
                &task.model,
                &provider_session,
                &messages,
                &specifications,
                RequestOptions::new(Some(&task.system_prompt), &task.thinking_level),
                |event| {
                    let (text, thinking) = match event {
                        providers::StreamEvent::Text(text) => (text, false),
                        providers::StreamEvent::Thinking(text) => (text, true),
                        // Tool arguments are counted in bulk once the call
                        // completes.
                        providers::StreamEvent::ToolCallProgress(_)
                        | providers::StreamEvent::ToolCallComplete(_) => return,
                    };
                    let chars = text.chars().count();
                    if chars > 0 {
                        streamed_chars += chars;
                        stream_hub.record_tps_chars(chars, Instant::now());
                        stream_hub.set_activity(
                            &stream_path,
                            if thinking {
                                AgentActivity::Thinking
                            } else {
                                AgentActivity::Working
                            },
                        );
                    }
                },
            );
            let completion = match completion {
                Ok(completion) => completion,
                Err(error) => {
                    return TurnOutcome::failed(messages, usage, format!("{error:#}"));
                }
            };
            for call in &completion.tool_calls {
                let chars = call.arguments.chars().count();
                streamed_chars += chars;
                stream_hub.record_tps_chars(chars, Instant::now());
            }
            stream_hub.record_tps_usage(
                completion.usage.output_tokens,
                streamed_chars,
                Instant::now(),
            );
            usage = add_usage(usage, completion.usage);
            if cancel.load(Ordering::Relaxed) {
                return TurnOutcome::stopped(messages, usage);
            }
            if completion.tool_calls.is_empty() {
                let result = completion.text.clone();
                messages.push(ChatMessage::assistant_with_thinking(
                    completion.text,
                    completion.thinking,
                    completion.thinking_signature,
                ));
                return TurnOutcome::completed(messages, usage, result);
            }
            let checkpoint = messages.len();
            let calls = completion.tool_calls.clone();
            messages.push(ChatMessage::assistant_tools_with_thinking(
                completion.text,
                completion.thinking,
                completion.thinking_signature,
                completion.tool_calls,
            ));
            hub.set_activity(&task.path, AgentActivity::Tool);
            let results = {
                let environment = ToolEnvironment {
                    cwd: &task.cwd,
                    data_dir: &task.data_dir,
                    config_dir: &task.config_dir,
                    session_id: &task.session_id,
                    session_file: None,
                    model: &task.model.id,
                    thinking_level: &task.thinking_level,
                    conversation: &messages,
                };
                let tool_hub = hub.clone();
                let tool_path = task.path.clone();
                let start_calls = calls.clone();
                crate::tools::execute_batch(
                    &mut tools,
                    &calls,
                    &environment,
                    &cancel,
                    &|index| {
                        if let Some(call) = start_calls.get(index) {
                            tool_hub.tool_started(&tool_path, index, call);
                        }
                    },
                    &|_, _| {},
                    &mut |index, _, _| tool_hub.tool_finished(&tool_path, index),
                )
            };
            if cancel.load(Ordering::Relaxed) || results.len() != calls.len() {
                messages.truncate(checkpoint);
                return TurnOutcome::stopped(messages, usage);
            }
            for (call, (result, _)) in calls.into_iter().zip(results) {
                messages.push(ChatMessage::tool_with_images(
                    result.output,
                    call.id,
                    result.images,
                    result.is_error,
                ));
            }
            hub.set_activity(&task.path, AgentActivity::Working);
            hub.checkpoint_conversation(&task.path, &messages);
        }
    }
}

pub(crate) fn is_tool(name: &str) -> bool {
    name == AGENT_TOOL
}

/// The single subagent interface, declared once with a stable schema so the
/// request prefix does not change between model calls and invalidate provider
/// prompt caching.
pub(crate) static SPEC: LazyLock<ToolSpec> = LazyLock::new(|| ToolSpec {
    name: AGENT_TOOL.into(),
    description: "manage background subagents (`spawn`, `message`, `wait`, `list`, `stop`).".into(),
    parameters: json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": AGENT_ACTIONS,
                "description": "operation to perform"
            },
            "task_name": {"type": "string", "description": "spawn: task name (lowercase letters, digits, underscores)"},
            "message": {"type": "string", "description": "spawn: initial task; message: message text"},
            "fork_turns": {"type": "string", "description": "spawn: `none` for a fresh context, `all` to inherit the conversation history"},
            "model": {"type": "string", "description": "spawn: optional model override (provider/id)"},
            "thinking_level": {"type": "string", "description": "spawn: optional thinking level override"},
            "target": {"type": "string", "description": "message/stop: agent id or task path"},
            "timeout_ms": {"type": "integer", "description": "wait: timeout in milliseconds (default 30000, min 10000, max 3600000)"},
            "path_prefix": {"type": "string", "description": "list: task-path prefix filter"}
        },
        "required": ["action"],
        "additionalProperties": false
    }),
});

pub(crate) fn root_preamble() -> String {
    "you are the root orchestrator in a team of collaborative agents communicating via the `agent` tool.".to_owned()
}

pub(crate) fn subagent_preamble(path: &str) -> String {
    format!(
        "you are an agent under `{path}` in a team of collaborative agents communicating via the `agent` tool."
    )
}

pub(crate) fn execute(
    surface: &AgentSurface,
    name: &str,
    arguments: &str,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
) -> ToolResult {
    if name != AGENT_TOOL {
        return failure(format!("Unknown tool: {name}"));
    }
    let (action, args) = match parse_action(&SPEC, &AGENT_ACTIONS, arguments) {
        Ok(parsed) => parsed,
        Err(error) => return failure(format!("{name}: {error}")),
    };
    if matches!(action.as_str(), "spawn" | "message" | "stop")
        && cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return failure(format!("{name} {action}: Cancelled"));
    }
    let result = match action.as_str() {
        "spawn" => spawn_tool(surface, args, environment),
        "message" => send_message_tool(surface, args),
        "wait" => wait_tool(surface, args, cancelled),
        "list" => list_tool(surface, args),
        "stop" => stop_tool(surface, args),
        _ => unreachable!("validated action"),
    };
    result.unwrap_or_else(|message| failure(format!("{AGENT_TOOL} {action}: {message}")))
}

fn spawn_tool(
    surface: &AgentSurface,
    args: Value,
    environment: &ToolEnvironment<'_>,
) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        task_name: String,
        message: String,
        fork_turns: Option<String>,
        model: Option<String>,
        thinking_level: Option<String>,
    }

    let args: Args = parse_args(args)?;
    let fork_history = match args
        .fork_turns
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => true,
        Some(value) if value.eq_ignore_ascii_case("all") => true,
        Some(value) if value.eq_ignore_ascii_case("none") => false,
        Some(_) => return Err("`fork_turns` must be `none` or `all`".into()),
    };
    let path = surface.hub.spawn(
        surface,
        environment,
        SpawnRequest {
            task_name: args.task_name,
            message: args.message,
            fork_history,
            model: args.model,
            thinking_level: args.thinking_level,
        },
    )?;
    Ok(ok(json!({
        "task_name": path,
        "status": "running"
    })))
}

fn send_message_tool(surface: &AgentSurface, args: Value) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        target: String,
        message: String,
    }

    let args: Args = parse_args(args)?;
    let (target, status) = surface
        .hub
        .send_message(&surface.path, &args.target, &args.message)?;
    Ok(ok(json!({
        "target": target,
        "status": status.label(),
        "delivered": true
    })))
}

fn wait_tool(
    surface: &AgentSurface,
    args: Value,
    cancelled: Option<&AtomicBool>,
) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        timeout_ms: Option<i64>,
    }

    let args: Args = parse_args(args)?;
    let requested = args.timeout_ms;
    let timeout_ms = match requested {
        Some(ms) if ms > MAX_WAIT_TIMEOUT_MS => {
            return Err(format!("timeout_ms must be at most {MAX_WAIT_TIMEOUT_MS}"));
        }
        Some(ms) => ms.max(MIN_WAIT_TIMEOUT_MS),
        None => DEFAULT_WAIT_TIMEOUT_MS,
    };
    let (timed_out, updates) = surface.hub.wait_mailbox(
        &surface.path,
        Duration::from_millis(timeout_ms as u64),
        cancelled,
    )?;
    let message = if timed_out {
        if let Some(requested) = requested
            && requested < timeout_ms
        {
            format!(
                "Wait timed out.\n\nRequested timeout of {requested}ms was clamped to the minimum of {timeout_ms}ms."
            )
        } else {
            "Wait timed out.".to_owned()
        }
    } else {
        "Wait completed.".to_owned()
    };
    let updates = updates
        .into_iter()
        .map(|incoming| {
            json!({
                "type": incoming.kind.message_type(),
                "sender": incoming.from
            })
        })
        .collect::<Vec<_>>();
    Ok(ok(json!({
        "message": message,
        "timed_out": timed_out,
        "updates": updates
    })))
}

fn list_tool(surface: &AgentSurface, args: Value) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        path_prefix: Option<String>,
    }

    let args: Args = parse_args(args)?;
    Ok(ok(surface
        .hub
        .list_agents(&surface.path, args.path_prefix.as_deref())))
}

fn stop_tool(surface: &AgentSurface, args: Value) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        target: String,
    }

    let args: Args = parse_args(args)?;
    let previous = surface.hub.stop(&surface.path, &args.target)?;
    Ok(ok(json!({ "previous_status": previous.label() })))
}

fn ok(value: Value) -> ToolResult {
    ToolResult {
        output: value.to_string(),
        images: Vec::new(),
        is_error: false,
    }
}

fn failure(message: String) -> ToolResult {
    ToolResult {
        output: message,
        images: Vec::new(),
        is_error: true,
    }
}

fn spawn_path(caller: &str, task_name: &str) -> Result<String, String> {
    let task_name = task_name.trim();
    if task_name.is_empty()
        || task_name.len() > MAX_TASK_NAME_CHARS
        || !task_name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
    {
        return Err("task_name must be 1-32 lowercase letters, digits, or underscores".into());
    }
    let path = join_relative(caller, task_name);
    if path == ROOT {
        return Err("task_name `root` is reserved for the root agent".into());
    }
    if path.len() > MAX_PATH_CHARS {
        return Err(format!("agent path exceeds {MAX_PATH_CHARS} characters"));
    }
    Ok(path)
}

fn join_relative(caller: &str, relative: &str) -> String {
    let relative = relative.trim_start_matches('/');
    if caller == ROOT {
        relative.to_owned()
    } else {
        format!("{}/{}", caller.trim_end_matches('/'), relative)
    }
}

/// Normalize legacy `/root/worker` and `/worker` spellings to `worker`, while
/// keeping the root agent itself as `root`.
fn normalize_path_reference(value: &str) -> String {
    let trimmed = value.trim().trim_start_matches('/');
    if trimmed == ROOT {
        ROOT.to_owned()
    } else if let Some(rest) = trimmed.strip_prefix("root/") {
        rest.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn resolve_target(state: &HubState, caller: &str, target: &str) -> Result<String, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("target must not be empty".into());
    }
    if let Some(agent) = state.agents.iter().find(|agent| agent.id == target) {
        return Ok(agent.path.clone());
    }
    let normalized = normalize_path_reference(target);
    // Explicit root paths must never fall back to a similarly named child.
    if target.starts_with('/') || target.starts_with("root/") || normalized == ROOT {
        if normalized == ROOT || state.agent_index(&normalized).is_some() {
            return Ok(normalized);
        }
        return Err(format!("Agent {target} was not found."));
    }
    let mut candidates = vec![join_relative(caller, &normalized)];
    if caller != ROOT {
        let parent = caller.rsplit_once('/').map_or(ROOT, |(parent, _)| parent);
        candidates.push(join_relative(parent, &normalized));
    }
    for candidate in &candidates {
        if state.agent_index(candidate).is_some() {
            return Ok(candidate.clone());
        }
    }
    let suffix = format!("/{normalized}");
    let mut matches = state
        .agents
        .iter()
        .filter(|record| record.path == normalized || record.path.ends_with(&suffix));
    if let Some(record) = matches.next()
        && matches.next().is_none()
    {
        return Ok(record.path.clone());
    }
    Err(format!("Agent {target} was not found."))
}

fn resolve_model(
    parent: &ModelChoice,
    requested: Option<&str>,
    data_dir: &Path,
) -> Result<ModelChoice, String> {
    let Some(query) = requested.map(str::trim).filter(|query| !query.is_empty()) else {
        return Ok(parent.clone());
    };
    let choices = providers::models(data_dir);
    let choice = if let Some((provider, id)) = query.split_once('/') {
        choices
            .into_iter()
            .find(|model| model.provider == provider && model.id == id)
    } else {
        let mut matches = choices
            .into_iter()
            .filter(|model| model.id == query || model.name.eq_ignore_ascii_case(query));
        let first = matches.next();
        if matches.next().is_some() {
            return Err(format!(
                "Model {query} is ambiguous; use provider/id to choose one."
            ));
        }
        first
    };
    choice.ok_or_else(|| {
        format!("Unknown model {query}. Use /models to see available cached models.")
    })
}

fn available_thinking_levels(model: &ModelChoice) -> Vec<String> {
    let mut levels = if model.thinking_levels.is_empty() {
        providers::DEFAULT_THINKING_LEVELS
            .iter()
            .map(|level| (*level).to_owned())
            .collect()
    } else {
        model.thinking_levels.clone()
    };
    levels.sort_by_key(|level| match level.as_str() {
        "off" => 0,
        "minimal" => 1,
        "low" => 2,
        "medium" => 3,
        "high" => 4,
        "xhigh" => 5,
        "max" => 6,
        _ => usize::MAX,
    });
    levels
}

fn resolve_thinking_level(
    model: &ModelChoice,
    requested: Option<&str>,
    inherited: &str,
) -> Result<String, String> {
    let levels = available_thinking_levels(model);
    if let Some(requested) = requested.map(str::trim).filter(|level| !level.is_empty()) {
        if levels.iter().any(|level| level == requested) {
            return Ok(requested.to_owned());
        }
        return Err(format!(
            "Unknown thinking_level {requested} for {}/{} (available: {}).",
            model.provider,
            model.id,
            levels.join(", ")
        ));
    }
    if levels.iter().any(|level| level == inherited) {
        return Ok(inherited.to_owned());
    }
    let preferred = [model.default_thinking_level.as_str(), "medium", "high"]
        .into_iter()
        .find(|level| !level.is_empty() && levels.iter().any(|available| available == level));
    Ok(preferred
        .or_else(|| levels.first().map(String::as_str))
        .unwrap_or(inherited)
        .to_owned())
}

fn fork_conversation(conversation: &[ChatMessage], same_model: bool) -> Vec<ChatMessage> {
    let mut history = conversation.to_vec();
    if !same_model {
        for message in &mut history {
            message.thinking.clear();
            message.thinking_signature = None;
        }
    }
    // The current in-flight tool batch has no results yet; do not fork an
    // unresolved assistant tool-call turn into the child.
    if history
        .last()
        .is_some_and(|message| message.role == "assistant" && !message.tool_calls.is_empty())
    {
        history.pop();
    }
    history
}

fn format_context(recipient: &str, incoming: &Incoming) -> String {
    format!(
        "Message Type: {}\nTask name: {recipient}\nSender: {}\nPayload:\n{}",
        incoming.kind.message_type(),
        incoming.from,
        incoming.text
    )
}

fn delivery_notice(incoming: &Incoming) -> ChatItem {
    let status = match incoming.kind {
        IncomingKind::Message => "message",
        IncomingKind::Completion { failed: false } => "completed",
        IncomingKind::Completion { failed: true } => "failed",
    };
    ChatItem::ToolCall {
        id: String::new(),
        name: AGENT_TOOL.into(),
        arguments: format!("{} {status}", incoming.from),
        result: incoming.text.clone(),
        images: Vec::new(),
        is_error: false,
        timing: Timing::new(0, 0),
    }
}

fn tool_action(arguments: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(arguments).ok()?;
    value
        .get("action")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn elapsed_with_budget(elapsed: Duration, budget: Option<Duration>) -> String {
    match budget {
        Some(budget) => format!(
            "{}/{}",
            crate::blocks::format_duration(elapsed),
            crate::blocks::format_duration(budget)
        ),
        None => crate::blocks::format_duration(elapsed),
    }
}

fn tool_budget(arguments: &str) -> Option<Duration> {
    let value = serde_json::from_str::<Value>(arguments).ok()?;
    if let Some(seconds) = value
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
    {
        return Duration::try_from_secs_f64(seconds).ok();
    }
    value
        .get("timeout_ms")
        .and_then(Value::as_f64)
        .filter(|milliseconds| milliseconds.is_finite() && *milliseconds > 0.0)
        .and_then(|milliseconds| Duration::try_from_secs_f64(milliseconds / 1_000.0).ok())
}

fn process_status_line(process: &crate::processes::ProcessInfo, indent: &str) -> String {
    format!(
        "{indent}&{} {} {}",
        process.handle,
        process.status.label(),
        elapsed_with_budget(process.elapsed, process.timeout)
    )
}

#[cfg(test)]
fn preview_line(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or_default().trim();
    limit_text(first, max_chars)
}

fn limit_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut output = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        output.push_str(SUMMARY_LINES);
    }
    output
}

fn add_usage(left: Usage, right: Usage) -> Usage {
    Usage {
        unclassified_tokens: left
            .unclassified_tokens
            .saturating_add(right.unclassified_tokens),
        input_tokens: left.input_tokens.saturating_add(right.input_tokens),
        output_tokens: left.output_tokens.saturating_add(right.output_tokens),
        cache_read_tokens: left
            .cache_read_tokens
            .saturating_add(right.cache_read_tokens),
        cache_write_tokens: left
            .cache_write_tokens
            .saturating_add(right.cache_write_tokens),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::session::SessionManager;
    use crate::test_http::{read_request, respond_sse};

    use std::sync::Condvar;

    fn test_model() -> ModelChoice {
        ModelChoice {
            provider: "test".into(),
            provider_name: "Test".into(),
            id: "model".into(),
            name: "Test Model".into(),
            context_window: Some(100_000),
            max_context_window: None,
            max_tokens: None,
            input_cost: 1_000_000.0,
            output_cost: 2_000_000.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: std::collections::BTreeMap::new(),
            input: Vec::new(),
        }
    }

    fn root_surface(hub: &SubagentHub) -> AgentSurface {
        AgentSurface::root(hub.clone(), test_model(), "medium".into())
    }

    fn spawn_agent(
        hub: &SubagentHub,
        directory: &Path,
        surface: &AgentSurface,
        task_name: &str,
        message: &str,
    ) -> Result<String, String> {
        let environment = ToolEnvironment {
            cwd: directory,
            data_dir: directory,
            config_dir: directory,
            session_id: "session",
            session_file: None,
            model: &surface.model.id,
            thinking_level: &surface.thinking_level,
            conversation: &[],
        };
        hub.spawn(
            surface,
            &environment,
            SpawnRequest {
                task_name: task_name.into(),
                message: message.into(),
                fork_history: true,
                model: None,
                thinking_level: None,
            },
        )
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for subagent state"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[derive(Debug)]
    struct ImmediateExecutor {
        result: String,
        usage: Usage,
    }

    impl TurnExecutor for ImmediateExecutor {
        fn run(
            &self,
            mut task: TurnTask,
            _hub: SubagentHub,
            _cancel: Arc<AtomicBool>,
        ) -> TurnOutcome {
            task.messages
                .push(ChatMessage::assistant(self.result.clone()));
            TurnOutcome::completed(task.messages, self.usage, self.result.clone())
        }
    }

    #[derive(Debug)]
    struct BlockingExecutor {
        started: Mutex<Vec<Vec<ChatMessage>>>,
        released: Mutex<bool>,
        wake: Condvar,
    }

    impl Default for BlockingExecutor {
        fn default() -> Self {
            Self {
                started: Mutex::new(Vec::new()),
                released: Mutex::new(false),
                wake: Condvar::new(),
            }
        }
    }

    impl BlockingExecutor {
        fn started_count(&self) -> usize {
            self.started.lock().unwrap().len()
        }

        fn started_messages(&self, index: usize) -> Vec<ChatMessage> {
            self.started.lock().unwrap()[index].clone()
        }

        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.wake.notify_all();
        }
    }

    impl TurnExecutor for BlockingExecutor {
        fn run(&self, task: TurnTask, _hub: SubagentHub, cancel: Arc<AtomicBool>) -> TurnOutcome {
            self.started.lock().unwrap().push(task.messages.clone());
            let mut released = self.released.lock().unwrap();
            while !*released {
                if cancel.load(Ordering::Relaxed) {
                    return TurnOutcome::stopped(task.messages, Usage::default());
                }
                let (next, _) = self
                    .wake
                    .wait_timeout(released, Duration::from_millis(5))
                    .unwrap();
                released = next;
            }
            let mut messages = task.messages;
            messages.push(ChatMessage::assistant("finished"));
            TurnOutcome::completed(messages, Usage::default(), "finished".into())
        }
    }

    #[test]
    fn spawn_completes_and_delivers_a_final_answer_with_cost() {
        let hub = SubagentHub::with_executor(Arc::new(ImmediateExecutor {
            result: "answer".into(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            },
        }));
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        let path = spawn_agent(&hub, directory.path(), &surface, "worker", "inspect").unwrap();
        assert_eq!(path, "worker");

        wait_until(|| {
            hub.lock()
                .mailbox_entries(ROOT)
                .is_some_and(|mailbox| !mailbox.entries.is_empty())
        });
        assert_eq!(hub.running_count(), 0);
        assert!((hub.total_cost_usd() - 20.0).abs() < 1e-9);

        let delivered = hub.take_delivered(ROOT);
        assert_eq!(delivered.len(), 1);
        assert_eq!(
            delivered[0].context,
            "Message Type: FINAL_ANSWER\nTask name: root\nSender: worker\nPayload:\nanswer"
        );
        let ChatItem::ToolCall {
            id,
            name,
            arguments,
            result,
            is_error,
            ..
        } = &delivered[0].notice
        else {
            panic!("expected a tool notice");
        };
        assert!(id.is_empty());
        assert_eq!(name, AGENT_TOOL);
        assert_eq!(arguments, "worker completed");
        assert_eq!(result, "answer");
        assert!(!is_error);

        let status = hub.status_text();
        assert!(status.contains("worker  idle"), "{status}");
        assert!(status.contains("1 turn"), "{status}");
        assert!(status.contains("test/model"), "{status}");
        assert!(status.contains("result: answer"), "{status}");
    }

    #[test]
    fn explicit_root_targets_never_fall_back_to_relative_children() {
        let hub = SubagentHub::with_executor(Arc::new(BlockingExecutor::default()));
        let directory = tempfile::tempdir().unwrap();
        let mut surface = root_surface(&hub);
        surface.path = spawn_agent(&hub, directory.path(), &surface, "parent", "wait").unwrap();
        spawn_agent(&hub, directory.path(), &surface, "child", "wait").unwrap();
        {
            let state = hub.lock();
            for target in ["child", "root/parent/child", "/root/parent/child"] {
                assert_eq!(
                    resolve_target(&state, "parent", target).unwrap(),
                    "parent/child"
                );
            }
            for target in ["root/child", "/root/child", "/child"] {
                assert!(resolve_target(&state, "parent", target).is_err());
            }
        }
        hub.shutdown();
    }

    #[test]
    fn mailbox_delivery_uses_codex_message_format_for_messages() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "wait").unwrap();
        wait_until(|| executor.started_count() == 1);
        let (target, status) = hub.send_message(ROOT, "worker", "hello").unwrap();
        assert_eq!(target, "worker");
        assert_eq!(status, AgentState::Running);

        let delivered = hub.take_delivered("worker");
        assert_eq!(delivered.len(), 1);
        assert_eq!(
            delivered[0].context,
            "Message Type: MESSAGE\nTask name: worker\nSender: root\nPayload:\nhello"
        );
        hub.shutdown();
    }

    #[test]
    fn wait_returns_mailbox_summaries_and_times_out_without_consuming() {
        let hub = SubagentHub::new();
        let (timed_out, updates) = hub
            .wait_mailbox(ROOT, Duration::from_millis(10), None)
            .unwrap();
        assert!(timed_out);
        assert!(updates.is_empty());

        hub.send_message("worker", ROOT, "done").unwrap();
        let (timed_out, updates) = hub
            .wait_mailbox(ROOT, Duration::from_millis(100), None)
            .unwrap();
        assert!(!timed_out);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].from, "worker");
        assert_eq!(updates[0].kind.message_type(), "MESSAGE");
        // Waiting does not consume the mailbox; the next model request drains it.
        let delivered = hub.take_delivered(ROOT);
        assert_eq!(delivered.len(), 1);

        let cancel = AtomicBool::new(true);
        assert!(
            hub.wait_mailbox(ROOT, Duration::from_millis(100), Some(&cancel))
                .is_err()
        );
    }

    #[test]
    fn running_cap_and_mode_count_include_nested_children() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        for index in 0..DEFAULT_MAX_RUNNING_AGENTS {
            spawn_agent(
                &hub,
                directory.path(),
                &surface,
                &format!("worker_{index}"),
                "work",
            )
            .unwrap();
        }
        assert_eq!(hub.running_count(), DEFAULT_MAX_RUNNING_AGENTS);
        let error = spawn_agent(&hub, directory.path(), &surface, "extra", "work").unwrap_err();
        assert!(error.contains("No free subagent slots"), "{error}");

        let mut app = App::new("root".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.subagents = hub.clone();
        app.poll_subagents();
        assert!(
            app.status
                .active_modes
                .contains(&format!("{DEFAULT_MAX_RUNNING_AGENTS}subagent"))
        );

        executor.release();
        wait_until(|| hub.running_count() == 0);
        app.poll_subagents();
        assert!(app.status.active_modes.is_empty());
        assert_eq!(
            app.chat
                .iter()
                .filter(|item| matches!(item, ChatItem::Context(_)))
                .count(),
            DEFAULT_MAX_RUNNING_AGENTS,
            "each child delivers one completion"
        );

        let path = spawn_agent(&hub, directory.path(), &surface, "extra", "work").unwrap();
        assert_eq!(path, "extra");
        wait_until(|| hub.running_count() == 0);
        app.poll_subagents();
        assert_eq!(
            app.chat
                .iter()
                .filter(|item| matches!(item, ChatItem::Context(_)))
                .count(),
            DEFAULT_MAX_RUNNING_AGENTS + 1
        );
    }

    #[test]
    fn running_cap_does_not_count_the_root_agent() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        let root = RootRunGuard::new(hub.clone());
        for index in 0..DEFAULT_MAX_RUNNING_AGENTS {
            spawn_agent(
                &hub,
                directory.path(),
                &surface,
                &format!("worker_{index}"),
                "work",
            )
            .unwrap();
        }
        assert_eq!(hub.running_count(), DEFAULT_MAX_RUNNING_AGENTS);
        let error = spawn_agent(&hub, directory.path(), &surface, "extra", "work").unwrap_err();
        assert!(error.contains("No free subagent slots"), "{error}");
        drop(root);
        let error = spawn_agent(&hub, directory.path(), &surface, "extra", "work").unwrap_err();
        assert!(error.contains("No free subagent slots"), "{error}");
        executor.release();
        wait_until(|| hub.running_count() == 0);
        spawn_agent(&hub, directory.path(), &surface, "extra", "work").unwrap();
        assert_eq!(hub.running_count(), 1);
        executor.release();
        wait_until(|| hub.running_count() == 0);
    }

    #[test]
    fn configured_subagent_limit_caps_running_agents() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor_and_limits(executor.clone(), 2, 16);
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        for index in 0..2 {
            spawn_agent(
                &hub,
                directory.path(),
                &surface,
                &format!("worker_{index}"),
                "work",
            )
            .unwrap();
        }
        let error = spawn_agent(&hub, directory.path(), &surface, "extra", "work").unwrap_err();
        assert!(
            error.contains("No free subagent slots (2 agents are already running)"),
            "{error}"
        );
        assert!(hub.process_status_text().contains("> (2/2) 2 running"));
        executor.release();
        wait_until(|| hub.running_count() == 0);
    }

    #[test]
    fn send_message_wakes_idle_agents_and_running_inputs_continue_the_same_turn() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "first").unwrap();
        wait_until(|| executor.started_count() == 1);
        let (_, status) = hub.send_message(ROOT, "worker", "while running").unwrap();
        assert_eq!(status, AgentState::Running);
        assert_eq!(
            executor.started_count(),
            1,
            "running agents only queue input"
        );
        let (_, status) = hub.send_message(ROOT, "worker", "note").unwrap();
        assert_eq!(status, AgentState::Running);

        executor.release();
        wait_until(|| executor.started_count() == 2);
        wait_until(|| hub.running_count() == 0);
        assert_eq!(
            hub.take_delivered(ROOT).len(),
            1,
            "one completion after the queued work"
        );
        assert_eq!(hub.status_text().matches("2 turns").count(), 1);
        let second = executor.started_messages(1);
        let roles = second
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>();
        assert_eq!(roles, ["user", "assistant", "user", "user"]);
        assert_eq!(second[0].content, "first");
        assert_eq!(second[1].content, "finished");
        assert!(
            second[2].content.contains("Message Type: MESSAGE")
                && second[2].content.contains("while running")
        );
        assert!(
            second[3]
                .content
                .contains("Message Type: MESSAGE\nTask name: worker\nSender: root\nPayload:\nnote")
        );

        // An idle worker starts a new turn from the message action with its saved history.
        let (target, status) = hub.send_message(ROOT, "worker", "next task").unwrap();
        assert_eq!(target, "worker");
        assert_eq!(status, AgentState::Running);
        wait_until(|| executor.started_count() == 3);
        wait_until(|| hub.running_count() == 0);
        let third = executor.started_messages(2);
        assert_eq!(third.len(), 6);
        assert!(
            third
                .last()
                .unwrap()
                .content
                .contains("Message Type: MESSAGE")
        );
        assert!(third.last().unwrap().content.contains("next task"));
        assert_eq!(hub.status_text().matches("3 turns").count(), 1);
    }

    #[test]
    fn stop_ends_a_running_turn_without_sending_a_completion_and_message_resumes_it() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "work").unwrap();
        wait_until(|| executor.started_count() == 1);
        let previous = hub.stop(ROOT, "worker").unwrap();
        assert_eq!(previous, AgentState::Running);
        wait_until(|| hub.lock().agents[0].state == AgentState::Stopped);
        assert!(hub.take_delivered(ROOT).is_empty());
        let status = hub.status_text();
        assert!(status.contains("worker  stopped"), "{status}");
        assert!(hub.stop(ROOT, "worker").unwrap() == AgentState::Stopped);

        executor.release();
        let (_, state) = hub.send_message(ROOT, "worker", "try again").unwrap();
        assert_eq!(state, AgentState::Running);
        wait_until(|| hub.running_count() == 0);
        assert_eq!(hub.take_delivered(ROOT).len(), 1);
    }

    #[test]
    fn accepted_stop_suppresses_late_provider_failure_without_losing_usage() {
        #[derive(Debug)]
        struct LateFailure;
        impl TurnExecutor for LateFailure {
            fn run(
                &self,
                task: TurnTask,
                hub: SubagentHub,
                _cancel: Arc<AtomicBool>,
            ) -> TurnOutcome {
                hub.stop(ROOT, &task.path).unwrap();
                TurnOutcome::failed(
                    task.messages,
                    Usage {
                        input_tokens: 3,
                        ..Usage::default()
                    },
                    "connection closed".into(),
                )
            }
        }
        let hub = SubagentHub::with_executor(Arc::new(LateFailure));
        let directory = tempfile::tempdir().unwrap();
        spawn_agent(
            &hub,
            directory.path(),
            &root_surface(&hub),
            "worker",
            "work",
        )
        .unwrap();
        wait_until(|| hub.running_count() == 0);
        assert_eq!(hub.lock().agents[0].state, AgentState::Stopped);
        assert_eq!(hub.lock().agents[0].usage.input_tokens, 3);
        assert!(hub.take_delivered(ROOT).is_empty());
    }

    #[test]
    fn shutdown_cancels_running_agents_and_clears_the_team() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "work").unwrap();
        wait_until(|| executor.started_count() == 1);
        hub.shutdown();
        assert_eq!(hub.running_count(), 0);
        assert_eq!(hub.status_text(), "No subagents.");
        assert!(
            hub.spawn(
                &surface,
                &ToolEnvironment {
                    cwd: directory.path(),
                    data_dir: directory.path(),
                    config_dir: directory.path(),
                    session_id: "session",
                    session_file: None,
                    model: &surface.model.id,
                    thinking_level: &surface.thinking_level,
                    conversation: &[],
                },
                SpawnRequest {
                    task_name: "later".into(),
                    message: "work".into(),
                    fork_history: false,
                    model: None,
                    thinking_level: None,
                }
            )
            .is_err()
        );
        executor.release();
        wait_until(|| hub.lock().closed);
    }

    #[test]
    fn cancelled_agent_calls_cannot_launch_work_or_modify_mailboxes() {
        let hub = SubagentHub::with_executor(Arc::new(BlockingExecutor::default()));
        let surface = root_surface(&hub);
        let directory = tempfile::tempdir().unwrap();
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            config_dir: directory.path(),
            session_id: "test",
            session_file: None,
            model: &surface.model.id,
            thinking_level: &surface.thinking_level,
            conversation: &[],
        };
        for args in [
            r#"{"action":"spawn","task_name":"worker","message":"work"}"#,
            r#"{"action":"message","target":"root","message":"note"}"#,
        ] {
            let result = execute(
                &surface,
                AGENT_TOOL,
                args,
                &environment,
                Some(&AtomicBool::new(true)),
            );
            assert!(result.is_error);
        }
        assert!(hub.lock().agents.is_empty());
        assert!(hub.take_delivered(ROOT).is_empty());
    }

    #[test]
    fn tool_handlers_validate_arguments_and_round_trip_json() {
        let executor = Arc::new(ImmediateExecutor {
            result: "done".into(),
            usage: Usage::default(),
        });
        let hub = SubagentHub::with_executor(executor);
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            config_dir: directory.path(),
            session_id: "session",
            session_file: None,
            model: &surface.model.id,
            thinking_level: &surface.thinking_level,
            conversation: &[],
        };
        let result = execute(
            &surface,
            AGENT_TOOL,
            r#"{"action":"spawn","task_name":"worker","message":"do work","target":"","timeout_ms":10000,"path_prefix":""}"#,
            &environment,
            None,
        );
        assert!(!result.is_error, "{}", result.output);
        let value: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(value["task_name"], "worker");
        assert_eq!(
            resolve_target(&hub.lock(), ROOT, "agent-0").unwrap(),
            "worker"
        );
        wait_until(|| {
            hub.lock()
                .mailbox_entries(ROOT)
                .is_some_and(|mailbox| !mailbox.entries.is_empty())
        });

        let listed: Value = serde_json::from_str(
            &execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"list","path_prefix":"worker"}"#,
                &environment,
                None,
            )
            .output,
        )
        .unwrap();
        assert_eq!(
            listed["agents"],
            json!([{"agent_name": "worker", "agent_status": "idle"}])
        );
        let waited: Value = serde_json::from_str(
            &execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"wait","timeout_ms":10000}"#,
                &environment,
                None,
            )
            .output,
        )
        .unwrap();
        assert_eq!(waited["timed_out"], false);
        assert_eq!(waited["updates"][0]["type"], "FINAL_ANSWER");
        assert_eq!(waited["updates"][0]["sender"], "worker");

        let stopped: Value = serde_json::from_str(
            &execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"stop","target":"worker"}"#,
                &environment,
                None,
            )
            .output,
        )
        .unwrap();
        assert_eq!(stopped["previous_status"], "idle");
        assert!(
            execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"spawn","task_name":"Bad-Name","message":"x"}"#,
                &environment,
                None
            )
            .is_error
        );
        assert!(
            execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"spawn","task_name":"x","message":"x","fork_turns":"partial"}"#,
                &environment,
                None
            )
            .is_error
        );
        assert!(
            execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"followup_task","target":"root","message":"x"}"#,
                &environment,
                None
            )
            .output
            .contains("unknown action")
        );
        assert!(
            execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"message","target":"missing","message":"x"}"#,
                &environment,
                None
            )
            .is_error
        );
        assert!(
            execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"wait","timeout_ms":3600001}"#,
                &environment,
                None
            )
            .is_error
        );
        assert!(
            execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"list","path_prefix":"missing"}"#,
                &environment,
                None
            )
            .output
            .contains("[]")
        );
        assert!(execute(&surface, AGENT_TOOL, r#"{}"#, &environment, None).is_error);
        assert!(
            execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"list","extra":1}"#,
                &environment,
                None
            )
            .is_error
        );
        assert!(
            execute(
                &surface,
                AGENT_TOOL,
                r#"{"action":"missing"}"#,
                &environment,
                None
            )
            .is_error
        );
        assert!(execute(&surface, "agent_spawn", r#"{}"#, &environment, None).is_error);
    }

    #[test]
    fn preambles_name_the_agent_role_and_tool() {
        assert_eq!(
            root_preamble(),
            "you are the root orchestrator in a team of collaborative agents communicating via the `agent` tool."
        );
        assert_eq!(
            subagent_preamble("research/tests"),
            "you are an agent under `research/tests` in a team of collaborative agents communicating via the `agent` tool."
        );
    }

    #[test]
    fn fork_history_drops_an_unresolved_trailing_tool_round() {
        let conversation = vec![
            ChatMessage::user("parent"),
            ChatMessage::assistant("ok"),
            ChatMessage::assistant_tools(
                "spawning",
                vec![providers::ToolCall {
                    id: "call".into(),
                    name: AGENT_TOOL.into(),
                    arguments: r#"{"action":"spawn"}"#.into(),
                }],
            ),
        ];
        assert_eq!(fork_conversation(&conversation, true).len(), 2);
        assert_eq!(fork_conversation(&conversation[..2], true).len(), 2);
        let mut with_thinking = conversation[..2].to_vec();
        with_thinking[1].thinking = "plan".into();
        with_thinking[1].thinking_signature = Some("sig".into());
        let forked = fork_conversation(&with_thinking, false);
        assert!(forked[1].thinking.is_empty());
        assert!(forked[1].thinking_signature.is_none());
        assert_eq!(fork_conversation(&with_thinking, true)[1].thinking, "plan");
    }

    #[test]
    fn status_is_empty_without_agents_and_cost_and_usage_accumulate() {
        let hub = SubagentHub::with_executor(Arc::new(BlockingExecutor::default()));
        assert_eq!(hub.status_text(), "No subagents.");
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            config_dir: directory.path(),
            session_id: "session",
            session_file: None,
            model: &surface.model.id,
            thinking_level: &surface.thinking_level,
            conversation: &[],
        };
        hub.spawn(
            &surface,
            &environment,
            SpawnRequest {
                task_name: "worker".into(),
                message: "work".into(),
                fork_history: false,
                model: None,
                thinking_level: None,
            },
        )
        .unwrap();
        hub.shutdown();
        assert_eq!(hub.status_text(), "No subagents.");
        assert_eq!(hub.total_cost_usd(), 0.0);
    }

    #[test]
    fn unified_ps_status_lists_processes_agents_tools_and_timeouts() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "work").unwrap();
        wait_until(|| executor.started_count() == 1);
        let child_surface = AgentSurface {
            hub: hub.clone(),
            path: "worker".into(),
            model: test_model(),
            thinking_level: "medium".into(),
        };
        spawn_agent(&hub, directory.path(), &child_surface, "child", "subwork").unwrap();
        wait_until(|| executor.started_count() == 2);

        let processes = hub.processes();
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            config_dir: directory.path(),
            session_id: "session",
            session_file: None,
            model: "model",
            thinking_level: "medium",
            conversation: &[],
        };
        let start = |owner: &str, arguments: Value| {
            let result = crate::processes::execute_with_owner(
                &processes,
                owner,
                crate::processes::BACKGROUND_TOOL,
                &arguments.to_string(),
                &environment,
                None,
            );
            assert!(!result.is_error, "{}", result.output);
        };
        start(
            ROOT,
            json!({"action":"run","handle":"bash_one","command":"sleep 30","timeout":5}),
        );
        start(
            ROOT,
            json!({"action":"run","handle":"bash_two","command":"sleep 30"}),
        );
        start(
            "worker",
            json!({"action":"run","handle":"agent_one_async","command":"sleep 30","timeout":2}),
        );
        wait_until(|| processes.running_count() == 3);

        hub.set_activity("worker", AgentActivity::Thinking);
        hub.tool_started(
            "worker",
            0,
            &crate::providers::ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"sleep 1","timeout":4}"#.into(),
            },
        );
        hub.set_activity("worker/child", AgentActivity::Tool);
        hub.tool_started(
            "worker/child",
            0,
            &crate::providers::ToolCall {
                id: "call_2".into(),
                name: "bash".into(),
                arguments: r#"{"command":"sleep 1"}"#.into(),
            },
        );

        assert_eq!(hub.running_bash_count(), 2);
        hub.root_tool_started(
            0,
            &crate::providers::ToolCall {
                id: "call_root".into(),
                name: "bash".into(),
                arguments: r#"{"command":"sleep 1"}"#.into(),
            },
        );
        assert_eq!(hub.running_bash_count(), 3);
        hub.root_tool_finished(0);
        assert_eq!(hub.running_bash_count(), 2);

        let status = hub.process_status_text();
        let lines = status.lines().collect::<Vec<_>>();
        assert!(lines[0].starts_with("&bash_one running "), "{status}");
        assert!(
            lines
                .iter()
                .any(|line| { line.starts_with("&bash_one running ") && line.ends_with("/5.0s") }),
            "{status}"
        );
        assert!(
            lines
                .iter()
                .any(|line| { line.starts_with("&bash_two running ") && !line.contains('/') }),
            "{status}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with(">worker thinking ")),
            "{status}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("  $bash running ") && line.ends_with("/4.0s")),
            "{status}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("  &agent_one_async running ")
                    && line.ends_with("/2.0s")),
            "{status}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("  >worker/child in tool call ")),
            "{status}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("    $bash running ") && !line.contains('/')),
            "{status}"
        );
        assert!(
            lines.iter().any(|line| {
                line.starts_with("& (3/16) 3 running, 0 exited, 0 stopped, 0 timed out, 0 failed")
            }),
            "{status}"
        );
        assert!(
            lines
                .iter()
                .any(|line| { line.starts_with("> (2/5) 2 running, 0 idle, 0 stopped, 0 failed") }),
            "{status}"
        );
        hub.shutdown();
    }

    #[test]
    fn ps_command_reports_combined_status_and_subagents_command_is_gone() {
        let mut app = App::new("root".into());
        assert!(crate::commands::find("subagents").is_none());
        crate::commands::find("ps")
            .unwrap()
            .execute(&mut app, "/ps");
        assert!(app.tree_view.is_none());
        assert!(matches!(
            app.chat.last(),
            Some(ChatItem::System { name, params, body, .. })
                if name == "process list"
                    && params == "$0 &0 >0"
                    && body.contains("& (0/16) 0 running, 0 exited, 0 stopped, 0 timed out, 0 failed")
                    && body.contains("> (0/5) 0 running, 0 idle, 0 stopped, 0 failed")
        ));
    }

    #[test]
    fn agent_tools_are_always_declared_stably_when_a_team_is_present() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        let mut tools = RunTools::with_subagents(
            directory.path(),
            directory.path(),
            directory.path(),
            surface,
        );
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            config_dir: directory.path(),
            session_id: "session",
            session_file: None,
            model: "model",
            thinking_level: "medium",
            conversation: &[],
        };
        let expected = vec![
            "bash".to_owned(),
            "view_image".to_owned(),
            AGENT_TOOL.to_owned(),
            crate::processes::BACKGROUND_TOOL.to_owned(),
        ];
        let names = |tools: &mut RunTools| {
            tools
                .specifications(&environment)
                .into_iter()
                .map(|spec| spec.name)
                .collect::<Vec<_>>()
        };
        let initial = names(&mut tools);
        assert_eq!(initial, expected);
        let spec = &SPEC;
        assert_eq!(spec.name, AGENT_TOOL);
        assert_eq!(
            spec.parameters["properties"]["action"]["enum"],
            json!(AGENT_ACTIONS)
        );

        let mut plain =
            crate::tools::RunTools::new(directory.path(), directory.path(), directory.path());
        assert!(!names(&mut plain).iter().any(|name| is_tool(name)));

        let calls = vec![providers::ToolCall {
            id: "call_1".into(),
            name: AGENT_TOOL.into(),
            arguments: r#"{"action":"spawn","task_name":"worker","message":"do work"}"#.into(),
        }];
        let results = crate::tools::execute_batch(
            &mut tools,
            &calls,
            &environment,
            &AtomicBool::new(false),
            &|_| {},
            &|_, _| {},
            &mut |_, _, _| {},
        );
        assert!(!results[0].0.is_error, "{}", results[0].0.output);
        wait_until(|| executor.started_count() == 1);
        assert_eq!(
            names(&mut tools),
            expected,
            "declarations stay stable while an agent runs"
        );

        executor.release();
        wait_until(|| hub.running_count() == 0);
        hub.take_delivered(ROOT);
        assert_eq!(
            names(&mut tools),
            expected,
            "declarations stay stable after an agent idles"
        );
    }

    #[test]
    fn idle_parent_wakes_for_delivery_and_accounts_cost_once() {
        let executor = Arc::new(ImmediateExecutor {
            result: "finished work".into(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            },
        });
        let hub = SubagentHub::with_executor(executor);
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("root".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.subagents = hub.clone();
        app.current_model = Some(test_model());
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "inspect").unwrap();
        wait_until(|| {
            hub.lock()
                .mailbox_entries(ROOT)
                .is_some_and(|mailbox| !mailbox.entries.is_empty())
        });

        app.poll_subagents();
        assert!(app.chat.iter().any(|item| matches!(
            item,
            ChatItem::Context(text) if text.contains("FINAL_ANSWER") && text.contains("finished work")
        )));
        assert!(app.chat.iter().any(|item| matches!(
            item,
            ChatItem::ToolCall { id, name, arguments, result, .. }
                if id.is_empty()
                    && name == AGENT_TOOL
                    && arguments == "worker completed"
                    && result == "finished work"
        )));
        assert!(app.chat.iter().any(|item| matches!(
            item,
            ChatItem::Assistant(text) if text.contains("dummy response")
        )));
        assert!((app.status.cost_usd - 20.0).abs() < 1e-9);
        assert_eq!(app.session.usage_totals().cost_usd, app.status.cost_usd);
        let count = app.chat.len();
        app.poll_subagents();
        assert_eq!(app.chat.len(), count, "mailbox is delivered only once");
    }

    #[test]
    fn default_executor_runs_a_tool_round_and_delivers_the_child_answer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let base = format!("http://{address}/openai/v1");
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            assert_eq!(
                request["messages"].as_array().unwrap().last().unwrap()["content"],
                "inspect repo"
            );
            assert!(request["tools"].as_array().unwrap().iter().any(
                |tool| tool["function"]["name"] == AGENT_TOOL
                    && tool["function"]["parameters"]["properties"]["action"]["enum"]
                        == json!(AGENT_ACTIONS)
            ));
            respond_sse(
                &mut stream,
                &[
                    json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"printf hi\"}"}}]}}]}),
                    json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                ],
            );

            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            let messages = request["messages"].as_array().unwrap();
            let tool_result = messages
                .iter()
                .find(|message| message["role"] == "tool")
                .unwrap();
            assert_eq!(tool_result["content"], "hi");
            respond_sse(
                &mut stream,
                &[
                    json!({"choices": [{"delta": {"content": "final answer"}}]}),
                    json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
                ],
            );
            base
        });

        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        providers::login_with_base_url(
            &data_dir,
            "bifrost",
            "",
            Some(&format!("http://{address}")),
        )
        .unwrap();
        let mut model = test_model();
        model.provider = "bifrost".into();
        model.provider_name = "Bifrost".into();
        model.id = "local/model".into();
        model.name = "Local".into();
        model.input_cost = 0.0;
        model.output_cost = 0.0;
        model.apis = std::collections::BTreeMap::from([(
            "chat-completions".into(),
            format!("http://{address}/openai/v1"),
        )]);
        providers::save_cache(
            &data_dir,
            &providers::CachedCatalog {
                provider: "bifrost".into(),
                endpoint: format!("http://{address}/openai/v1/models"),
                fetched_at: 0,
                models: vec![providers::ModelEndpoint {
                    input: Vec::new(),
                    id: model.id.clone(),
                    name: model.name.clone(),
                    apis: model.apis.clone(),
                    context_window: model.context_window,
                    max_context_window: model.max_context_window,
                    max_tokens: model.max_tokens,
                    input_cost: 0.0,
                    output_cost: 0.0,
                    cache_read_cost: 0.0,
                    cache_write_cost: 0.0,
                    thinking_levels: Vec::new(),
                    default_thinking_level: String::new(),
                }],
            },
        )
        .unwrap();
        let hub = SubagentHub::new();
        let surface = AgentSurface::root(hub.clone(), model, "off".into());
        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &data_dir,
            session_id: "session",
            session_file: None,
            model: "local/model",
            thinking_level: "off",
            conversation: &[],
        };
        hub.spawn(
            &surface,
            &environment,
            SpawnRequest {
                task_name: "worker".into(),
                message: "inspect repo".into(),
                fork_history: false,
                model: None,
                thinking_level: None,
            },
        )
        .unwrap();
        wait_until(|| {
            hub.lock()
                .mailbox_entries(ROOT)
                .is_some_and(|mailbox| !mailbox.entries.is_empty())
        });
        let delivered = hub.take_delivered(ROOT);
        assert!(
            delivered[0].context.ends_with("Payload:\nfinal answer"),
            "{}",
            delivered[0].context
        );
        assert!(
            hub.status_text().contains("worker  idle"),
            "{}",
            hub.status_text()
        );
        let streamed_tokens: f64 = hub
            .take_tps_events()
            .into_iter()
            .map(|(_, tokens)| tokens)
            .sum();
        assert!(
            streamed_tokens > 0.0,
            "child streaming must feed the TPS meter"
        );
        let _ = server.join().unwrap();
    }

    #[test]
    fn send_message_to_idle_parent_wakes_the_agent() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("root".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.subagents = hub.clone();
        app.current_model = Some(test_model());
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "work").unwrap();
        wait_until(|| executor.started_count() == 1);
        hub.send_message("worker", ROOT, "queued note").unwrap();
        app.poll_subagents();
        assert!(app.chat.iter().any(|item| matches!(
            item,
            ChatItem::Context(text) if text.contains("Message Type: MESSAGE") && text.contains("queued note")
        )));
        assert!(app.chat.iter().any(|item| matches!(
            item,
            ChatItem::ToolCall { id, name, arguments, result, .. }
                if id.is_empty()
                    && name == AGENT_TOOL
                    && arguments == "worker message"
                    && result == "queued note"
        )));
        assert!(app.chat.iter().any(|item| matches!(
            item,
            ChatItem::Assistant(text) if text.contains("dummy response")
        )));
        executor.release();
        hub.shutdown();
    }

    #[test]
    fn failed_or_stopped_turns_restart_for_a_pending_message() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "work").unwrap();
        wait_until(|| executor.started_count() == 1);
        hub.send_message(ROOT, "worker", "queued message").unwrap();
        let previous = hub.stop(ROOT, "worker").unwrap();
        assert_eq!(previous, AgentState::Running);
        wait_until(|| executor.started_count() == 2);
        let restarted = executor.started_messages(1);
        assert!(
            restarted
                .iter()
                .any(|message| message.content.contains("queued message"))
        );
        executor.release();
        wait_until(|| hub.running_count() == 0);
        let delivered = hub.take_delivered(ROOT);
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].context.contains("finished"));
    }

    #[derive(Debug)]
    struct NestedExecutor {
        release_grandchild: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        spawned: Mutex<Vec<String>>,
    }

    impl TurnExecutor for NestedExecutor {
        fn run(&self, task: TurnTask, hub: SubagentHub, _cancel: Arc<AtomicBool>) -> TurnOutcome {
            let mut messages = task.messages.clone();
            if task.path == "parent/child" {
                if let Some(receiver) = self.release_grandchild.lock().unwrap().take() {
                    let _ = receiver.recv_timeout(Duration::from_secs(3));
                }
                messages.push(ChatMessage::assistant("grandchild answer"));
                return TurnOutcome::completed(
                    messages,
                    Usage::default(),
                    "grandchild answer".into(),
                );
            }
            if task.path == "parent" {
                if messages
                    .iter()
                    .any(|message| message.content.contains("grandchild answer"))
                {
                    messages.push(ChatMessage::assistant("parent handled grandchild"));
                    return TurnOutcome::completed(
                        messages,
                        Usage::default(),
                        "parent handled grandchild".into(),
                    );
                }
                let surface = AgentSurface {
                    hub: hub.clone(),
                    path: task.path.clone(),
                    model: task.model.clone(),
                    thinking_level: task.thinking_level.clone(),
                };
                let environment = ToolEnvironment {
                    cwd: &task.cwd,
                    data_dir: &task.data_dir,
                    config_dir: &task.data_dir,
                    session_id: &task.session_id,
                    session_file: None,
                    model: &task.model.id,
                    thinking_level: &task.thinking_level,
                    conversation: &task.messages,
                };
                let child = hub
                    .spawn(
                        &surface,
                        &environment,
                        SpawnRequest {
                            task_name: "child".into(),
                            message: "child work".into(),
                            fork_history: false,
                            model: None,
                            thinking_level: None,
                        },
                    )
                    .unwrap();
                self.spawned.lock().unwrap().push(child);
                messages.push(ChatMessage::assistant("parent first"));
                return TurnOutcome::completed(messages, Usage::default(), "parent first".into());
            }
            messages.push(ChatMessage::assistant("root answer"));
            TurnOutcome::completed(messages, Usage::default(), "root answer".into())
        }
    }

    #[test]
    fn idle_non_root_parent_wakes_when_a_nested_child_completes() {
        let (release_sender, release_receiver) = std::sync::mpsc::channel();
        let executor = Arc::new(NestedExecutor {
            release_grandchild: Mutex::new(Some(release_receiver)),
            spawned: Mutex::new(Vec::new()),
        });
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "parent", "parent task").unwrap();
        wait_until(|| {
            hub.lock()
                .agents
                .iter()
                .any(|record| record.path == "parent/child")
        });
        wait_until(|| {
            hub.lock()
                .agents
                .iter()
                .any(|record| record.path == "parent" && record.state == AgentState::Idle)
        });
        assert_eq!(
            executor.spawned.lock().unwrap().as_slice(),
            ["parent/child"]
        );
        assert_eq!(hub.take_delivered(ROOT).len(), 1);
        assert!(hub.lock().agents.iter().any(|record| {
            record.path == "parent/child" && record.state == AgentState::Running
        }));

        release_sender.send(()).unwrap();
        let direct = wait_for_root_delivery(&hub);
        assert!(
            direct.context.contains("parent handled grandchild"),
            "{}",
            direct.context
        );
        assert_eq!(hub.running_count(), 0);
    }

    fn wait_for_root_delivery(hub: &SubagentHub) -> Delivered {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let delivered = hub.take_delivered(ROOT);
            if !delivered.is_empty() {
                return delivered.into_iter().next().unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for delivery: {}",
                hub.status_text()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn clear_resets_subagents_for_a_new_root_in_the_same_session() {
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::with_executor(executor.clone());
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new("root".into());
        app.install_session(SessionManager::in_memory(directory.path()));
        app.subagents = hub.clone();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "work").unwrap();
        wait_until(|| executor.started_count() == 1);
        crate::commands::find("clear")
            .unwrap()
            .execute(&mut app, "/clear");
        assert_eq!(hub.running_count(), 0);
        assert!(hub.lock().closed);
        assert_eq!(app.subagents.running_count(), 0);
        executor.release();
    }

    #[test]
    fn cost_only_usage_does_not_erase_session_context_accounting() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        session
            .append_usage(crate::session::SessionUsage {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 40,
                cache_write_tokens: 0,
                context_tokens: 80,
                context_estimated: false,
                context_prompt_tokens: 100,
                context_cache_read_tokens: 40,
                context_cache_write_tokens: 0,
                cost_usd: 1.0,
                missed_tokens: 0,
                missed_cost: 0.0,
            })
            .unwrap();
        session
            .append_usage(crate::session::SessionUsage {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_tokens: 0,
                context_estimated: false,
                context_prompt_tokens: 0,
                context_cache_read_tokens: 0,
                context_cache_write_tokens: 0,
                cost_usd: 2.0,
                missed_tokens: 0,
                missed_cost: 0.0,
            })
            .unwrap();
        assert_eq!(session.context_tokens(), 80);
        assert_eq!(session.cache_hit_rate(), Some(40.0));
        assert_eq!(session.cache_baseline(), Some((100, true)));
        assert!((session.usage_totals().cost_usd - 3.0).abs() < 1e-9);
    }

    #[test]
    fn subagent_tps_events_aggregate_into_the_parent_meter() {
        let hub = SubagentHub::with_executor(Arc::new(BlockingExecutor::default()));
        let now = Instant::now();
        hub.record_tps_chars(400, now);
        hub.record_tps_usage(60, 400, now);
        let total: f64 = hub
            .take_tps_events()
            .into_iter()
            .map(|(_, tokens)| tokens)
            .sum();
        assert!(
            (total - 60.0).abs() < 1e-9,
            "provider usage replaces the character estimate"
        );

        let mut app = App::new("root".into());
        app.subagents = hub.clone();
        hub.record_tps_chars(400, Instant::now());
        app.poll_subagents();
        assert!(app.status.tokens_per_second > 0.0);
    }

    #[test]
    fn exhausted_agent_ids_do_not_reuse_transcripts() {
        let dir = tempfile::tempdir().unwrap();
        let hub = SubagentHub::new();
        hub.lock().next_agent_id = u64::MAX;
        let error =
            spawn_agent(&hub, dir.path(), &root_surface(&hub), "worker", "task").unwrap_err();
        assert!(error.contains("exhausted"));
        assert_eq!(hub.running_count(), 0);
    }

    #[test]
    fn persisted_team_restores_transcripts_mailboxes_and_resumes_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let tree_id = crate::session::new_agent_tree_id();
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::open_with_executor(
            directory.path(),
            &tree_id,
            "session-1",
            executor.clone(),
        )
        .unwrap();
        assert_eq!(hub.tree_id().as_deref(), Some(tree_id.as_str()));
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "original task").unwrap();
        wait_until(|| executor.started_count() == 1);
        executor.release();
        wait_until(|| hub.running_count() == 0);
        assert_eq!(hub.take_delivered(ROOT).len(), 1);
        hub.shutdown();

        let restored = SubagentHub::open_with_executor(
            directory.path(),
            &tree_id,
            "session-1",
            executor.clone(),
        )
        .unwrap();
        let status = restored.status_text();
        assert!(status.contains("worker  idle"), "{status}");
        assert!(status.contains("result: finished"), "{status}");
        let mut delivered = restored.take_delivered(ROOT);
        // The earlier delivery was consumed before shutdown.
        assert!(delivered.is_empty());
        let (_, state) = restored.send_message(ROOT, "worker", "again").unwrap();
        assert_eq!(state, AgentState::Running);
        wait_until(|| restored.running_count() == 0);
        assert_eq!(executor.started_count(), 2);
        let second = executor.started_messages(1);
        assert_eq!(second[0].content, "original task");
        assert!(second.last().unwrap().content.contains("Payload:\nagain"));
        delivered = restored.take_delivered(ROOT);
        assert_eq!(delivered.len(), 1);
        restored.shutdown();
    }

    #[test]
    fn shutting_down_mid_turn_persists_stopped_checkpoint_and_pending_mail() {
        let directory = tempfile::tempdir().unwrap();
        let tree_id = crate::session::new_agent_tree_id();
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::open_with_executor(
            directory.path(),
            &tree_id,
            "session-2",
            executor.clone(),
        )
        .unwrap();
        let surface = root_surface(&hub);
        spawn_agent(&hub, directory.path(), &surface, "worker", "work").unwrap();
        wait_until(|| executor.started_count() == 1);
        hub.send_message(ROOT, "worker", "queued message").unwrap();
        hub.shutdown();
        executor.release();

        let restored = SubagentHub::open_with_executor(
            directory.path(),
            &tree_id,
            "session-2",
            executor.clone(),
        )
        .unwrap();
        let status = restored.status_text();
        assert!(status.contains("worker  stopped"), "{status}");
        assert_eq!(restored.take_delivered(ROOT).len(), 0);
        let (_, state) = restored.send_message(ROOT, "worker", "resume").unwrap();
        assert_eq!(state, AgentState::Running);
        wait_until(|| executor.started_count() == 2);
        wait_until(|| restored.running_count() == 0);
        let second = executor.started_messages(1);
        assert_eq!(second[0].content, "work");
        assert!(
            second
                .iter()
                .any(|message| message.content.contains("queued message"))
        );
        assert!(second.last().unwrap().content.contains("Payload:\nresume"));
        restored.shutdown();
    }

    #[test]
    fn opening_a_damaged_team_does_not_replace_its_manifest() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tree.manifest.json");
        for data in [
            b"{broken".to_vec(),
            empty_manifest_bytes("other", "owner").unwrap(),
        ] {
            fs::write(&path, &data).unwrap();
            assert!(SubagentHub::open(directory.path(), "tree", "owner").is_err());
            assert_eq!(fs::read(&path).unwrap(), data);
        }
        assert!(SubagentHub::open(directory.path(), "../tree", "owner").is_err());
    }

    #[test]
    fn archive_restore_and_delete_include_agent_trees() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let data = directory.path().join("data");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("hello".into()))
            .unwrap();
        let old_tree = session.begin_agent_tree().unwrap();
        let session_id = session.id().to_owned();
        let executor = Arc::new(ImmediateExecutor {
            result: "answer".into(),
            usage: Usage::default(),
        });
        let hub =
            SubagentHub::open_with_executor(&sessions, &old_tree, &session_id, executor.clone())
                .unwrap();
        let surface = AgentSurface::root(hub.clone(), test_model(), "medium".into());
        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data,
            config_dir: &data,
            session_id: &session_id,
            session_file: session.file(),
            model: &surface.model.id,
            thinking_level: &surface.thinking_level,
            conversation: &[],
        };
        hub.spawn(
            &surface,
            &environment,
            SpawnRequest {
                task_name: "worker".into(),
                message: "inspect".into(),
                fork_history: false,
                model: None,
                thinking_level: None,
            },
        )
        .unwrap();
        wait_until(|| {
            hub.lock()
                .mailbox_entries(ROOT)
                .is_some_and(|mailbox| !mailbox.entries.is_empty())
        });
        hub.shutdown();
        drop(session);

        let info = crate::session::list(&cwd, Some(&sessions), false, &data)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let unrelated = sessions.join(format!("{old_tree}.notes"));
        fs::write(&unrelated, "keep this").unwrap();
        let archive_path = crate::session::archive(&info, &data).unwrap();
        assert!(unrelated.exists());
        let sidecar = crate::session::archive_agents_dir(&archive_path);
        assert!(archive_path.exists());
        assert!(sidecar.join(format!("{old_tree}.manifest.json")).exists());
        assert!(
            crate::subagents::tree_file_paths(&sessions, &old_tree).is_empty(),
            "live tree files were moved into the archive"
        );
        assert!(!info.path.exists());

        let transcript = sidecar.join(format!("{old_tree}.agent-0.jsonl"));
        let original = fs::read(&transcript).unwrap();
        fs::write(&transcript, "{broken").unwrap();
        assert!(
            crate::session::restore_archive(&archive_path, &cwd, Some(&sessions), &data).is_err()
        );
        assert!(archive_path.exists());
        assert!(transcript.exists());
        fs::write(&transcript, original).unwrap();
        let restored_path =
            crate::session::restore_archive(&archive_path, &cwd, Some(&sessions), &data).unwrap();
        assert!(!archive_path.exists());
        assert!(!sidecar.exists());
        let restored = SessionManager::open(&restored_path, Some(&sessions)).unwrap();
        let new_tree = restored.agent_tree_id().unwrap();
        assert_ne!(new_tree, old_tree);
        assert_eq!(restored.id(), session_id);
        assert!(!crate::subagents::tree_file_paths(&sessions, &new_tree).is_empty());

        let loaded =
            SubagentHub::open_with_executor(&sessions, &new_tree, &session_id, executor).unwrap();
        let status = loaded.status_text();
        assert!(status.contains("worker  idle"), "{status}");
        assert!(status.contains("result: answer"), "{status}");
        assert_eq!(loaded.take_delivered(ROOT).len(), 1);
        loaded.shutdown();

        let info = crate::session::list(&cwd, Some(&sessions), false, &data)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let archive_path = crate::session::archive(&info, &data).unwrap();
        let sidecar = crate::session::archive_agents_dir(&archive_path);
        assert!(sidecar.exists());
        fs::remove_dir_all(&sidecar).unwrap();
        assert!(
            crate::session::restore_archive(&archive_path, &cwd, Some(&sessions), &data).is_err()
        );
        assert!(
            archive_path.exists(),
            "archive stays intact when tree data is missing"
        );
        crate::session::delete_archive(&archive_path).unwrap();
        assert!(!archive_path.exists());
        assert!(!sidecar.exists());
    }

    #[test]
    fn forked_sessions_clone_agent_trees_instead_of_sharing_mutable_state() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let data = directory.path().join("data");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("hello".into()))
            .unwrap();
        let old_tree = session.begin_agent_tree().unwrap();
        let owner = session.id().to_owned();
        let executor = Arc::new(BlockingExecutor::default());
        let hub = SubagentHub::open_with_executor(&sessions, &old_tree, &owner, executor.clone())
            .unwrap();
        let surface = AgentSurface::root(hub.clone(), test_model(), "medium".into());
        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data,
            config_dir: &data,
            session_id: &owner,
            session_file: session.file(),
            model: &surface.model.id,
            thinking_level: &surface.thinking_level,
            conversation: &[],
        };
        hub.spawn(
            &surface,
            &environment,
            SpawnRequest {
                task_name: "worker".into(),
                message: "inspect".into(),
                fork_history: false,
                model: None,
                thinking_level: None,
            },
        )
        .unwrap();
        executor.release();
        wait_until(|| hub.running_count() == 0);
        hub.shutdown();

        let forked = session.clone_current(&cwd, Some(&sessions)).unwrap();
        let forked_tree = forked.agent_tree_id().unwrap();
        assert_ne!(forked_tree, old_tree);
        let cloned =
            SubagentHub::open_with_executor(&sessions, &forked_tree, forked.id(), executor)
                .unwrap();
        assert_eq!(cloned.tree_id(), Some(forked_tree.clone()));
        assert!(cloned.status_text().contains("worker  idle"));
        assert!(!crate::subagents::tree_file_paths(&sessions, &old_tree).is_empty());
        assert!(!crate::subagents::tree_file_paths(&sessions, &forked_tree).is_empty());
        let reloaded = SessionManager::open(forked.file().unwrap(), Some(&sessions)).unwrap();
        assert_eq!(
            reloaded.agent_tree_id().as_deref(),
            Some(forked_tree.as_str())
        );
        cloned.shutdown();
    }

    #[test]
    fn app_loads_persisted_team_on_session_install_and_detaches_on_clear() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let data = directory.path().join("data");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session
            .append_message(ChatItem::User("hello".into()))
            .unwrap();
        let tree_id = session.begin_agent_tree().unwrap();
        let session_id = session.id().to_owned();
        let path = session.file().unwrap().to_owned();
        drop(session);
        let executor = Arc::new(ImmediateExecutor {
            result: "answer".into(),
            usage: Usage::default(),
        });
        let hub =
            SubagentHub::open_with_executor(&sessions, &tree_id, &session_id, executor).unwrap();
        let surface = AgentSurface::root(hub.clone(), test_model(), "medium".into());
        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data,
            config_dir: &data,
            session_id: &session_id,
            session_file: Some(&path),
            model: &surface.model.id,
            thinking_level: &surface.thinking_level,
            conversation: &[],
        };
        hub.spawn(
            &surface,
            &environment,
            SpawnRequest {
                task_name: "worker".into(),
                message: "inspect".into(),
                fork_history: false,
                model: None,
                thinking_level: None,
            },
        )
        .unwrap();
        wait_until(|| hub.running_count() == 0);
        hub.shutdown();

        let mut app = App::new("project".into());
        app.provider_data_dir = data.clone();
        app.config_dir = data.clone();
        app.install_session(SessionManager::open(&path, Some(&sessions)).unwrap());
        assert_eq!(app.subagents.tree_id().as_deref(), Some(tree_id.as_str()));
        assert!(app.subagents.status_text().contains("worker  idle"));
        assert!(app.subagents.status_text().contains("result: answer"));

        app.session.reset_leaf();
        let cleared = app.session.clone();
        app.install_session(cleared);
        assert!(app.subagents.tree_id().is_none());
        assert_eq!(app.subagents.status_text(), "No subagents.");
        assert!(!crate::subagents::tree_file_paths(&sessions, &tree_id).is_empty());
    }
}
