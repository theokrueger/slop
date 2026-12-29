//! Append-only JSONL session storage.
//!
//! Sessions live under `~/.local/share/qw/sessions/--<encoded-cwd>--/` and
//! contain a header followed by id/parentId entries. A session file is created
//! lazily once it contains a user or assistant message, so opening and closing
//! qw without chatting leaves no empty session behind.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::chat::ChatItem;
use crate::compaction::{self, CompactionPreparation};
use crate::providers;

pub const CURRENT_SESSION_VERSION: u32 = 1;

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHeader {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: u32,
    pub id: String,
    pub timestamp: u64,
    pub cwd: String,
    #[serde(
        rename = "parentSession",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<ChatItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SessionUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept_entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<crate::compaction::CompactionDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_tree: Option<String>,
}

#[derive(Debug, Clone)]
struct ProjectedEntry {
    entry_id: String,
    message: Option<ChatItem>,
    is_compaction: bool,
}

pub(crate) fn compaction_summary_text(summary: &str) -> String {
    format!(
        "The conversation history before this point was compacted into the following summary:\n\n<summary>\n{summary}\n</summary>"
    )
}

fn is_compaction_message(item: &ChatItem) -> bool {
    !item.is_tool_notice()
        && matches!(
            item,
            ChatItem::User(_)
                | ChatItem::UserWithImages { .. }
                | ChatItem::Context(_)
                | ChatItem::Assistant(_)
                | ChatItem::Thinking(_)
                | ChatItem::ToolCall { .. }
        )
}

fn starts_model_turn(item: &ChatItem) -> bool {
    item.user_text().is_some() || matches!(item, ChatItem::Context(_))
}

impl SessionEntry {
    fn message(id: String, parent_id: Option<String>, message: ChatItem) -> Self {
        Self {
            kind: "message".into(),
            id,
            parent_id,
            timestamp: now(),
            message: Some(message),
            provider: None,
            model_id: None,
            thinking_level: None,
            name: None,
            usage: None,
            summary: None,
            first_kept_entry_id: None,
            tokens_before: None,
            details: None,
            system_prompt: None,
            agent_tree: None,
        }
    }

    fn context(id: String, parent_id: Option<String>, text: String) -> Self {
        Self {
            kind: "context".into(),
            id,
            parent_id,
            timestamp: now(),
            message: Some(ChatItem::Context(text)),
            provider: None,
            model_id: None,
            thinking_level: None,
            name: None,
            usage: None,
            summary: None,
            first_kept_entry_id: None,
            tokens_before: None,
            details: None,
            system_prompt: None,
            agent_tree: None,
        }
    }

    fn model_change(
        id: String,
        parent_id: Option<String>,
        provider: String,
        model_id: String,
    ) -> Self {
        Self {
            kind: "model_change".into(),
            id,
            parent_id,
            timestamp: now(),
            message: None,
            provider: Some(provider),
            model_id: Some(model_id),
            thinking_level: None,
            name: None,
            usage: None,
            summary: None,
            first_kept_entry_id: None,
            tokens_before: None,
            details: None,
            system_prompt: None,
            agent_tree: None,
        }
    }

    fn thinking_level_change(
        id: String,
        parent_id: Option<String>,
        thinking_level: String,
    ) -> Self {
        Self {
            kind: "thinking_level_change".into(),
            id,
            parent_id,
            timestamp: now(),
            message: None,
            provider: None,
            model_id: None,
            thinking_level: Some(thinking_level),
            name: None,
            usage: None,
            summary: None,
            first_kept_entry_id: None,
            tokens_before: None,
            details: None,
            system_prompt: None,
            agent_tree: None,
        }
    }

    fn session_info(id: String, parent_id: Option<String>, name: String) -> Self {
        Self {
            kind: "session_info".into(),
            id,
            parent_id,
            timestamp: now(),
            message: None,
            provider: None,
            model_id: None,
            thinking_level: None,
            name: Some(name),
            usage: None,
            summary: None,
            first_kept_entry_id: None,
            tokens_before: None,
            details: None,
            system_prompt: None,
            agent_tree: None,
        }
    }

    fn usage(id: String, parent_id: Option<String>, usage: SessionUsage) -> Self {
        Self {
            kind: "usage".into(),
            id,
            parent_id,
            timestamp: now(),
            message: None,
            provider: None,
            model_id: None,
            thinking_level: None,
            name: None,
            usage: Some(usage),
            summary: None,
            first_kept_entry_id: None,
            tokens_before: None,
            details: None,
            system_prompt: None,
            agent_tree: None,
        }
    }

    fn compaction(
        id: String,
        parent_id: Option<String>,
        summary: String,
        first_kept_entry_id: String,
        tokens_before: u64,
        details: crate::compaction::CompactionDetails,
        system_prompt: Option<String>,
    ) -> Self {
        Self {
            kind: "compaction".into(),
            id,
            parent_id,
            timestamp: now(),
            message: None,
            provider: None,
            model_id: None,
            thinking_level: None,
            name: None,
            usage: None,
            summary: Some(summary),
            first_kept_entry_id: Some(first_kept_entry_id),
            tokens_before: Some(tokens_before),
            details: Some(details),
            system_prompt,
            agent_tree: None,
        }
    }

    fn agent_tree(id: String, parent_id: Option<String>, tree_id: String) -> Self {
        Self {
            kind: "agent_tree".into(),
            id,
            parent_id,
            timestamp: now(),
            message: None,
            provider: None,
            model_id: None,
            thinking_level: None,
            name: None,
            usage: None,
            summary: None,
            first_kept_entry_id: None,
            tokens_before: None,
            details: None,
            system_prompt: None,
            agent_tree: Some(tree_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub created: u64,
    pub modified: u64,
    pub message_count: usize,
    pub first_message: String,
    pub archived: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Context size of the final model request in this run, if recorded.
    #[serde(default)]
    pub context_tokens: u64,
    /// True when the endpoint omitted prompt usage for the last request.
    #[serde(default)]
    pub context_estimated: bool,
    /// Prompt tokens and cache breakdown of the final model request.
    #[serde(default)]
    pub context_prompt_tokens: u64,
    #[serde(default)]
    pub context_cache_read_tokens: u64,
    #[serde(default)]
    pub context_cache_write_tokens: u64,
    pub cost_usd: f64,
    #[serde(default)]
    pub missed_tokens: u64,
    #[serde(default)]
    pub missed_cost: f64,
}

impl SessionUsage {
    pub fn context_tokens(self) -> u64 {
        if self.context_tokens > 0 {
            self.context_tokens
        } else {
            // Older sessions stored only the aggregate run usage.
            self.input_tokens
                .saturating_add(self.cache_read_tokens)
                .saturating_add(self.cache_write_tokens)
                .saturating_add(self.output_tokens)
        }
    }

    /// Prompt tokens of the final request, falling back to the run total for
    /// sessions written before per-request accounting was stored.
    pub fn prompt_tokens(self) -> u64 {
        if self.context_tokens > 0 || self.context_prompt_tokens > 0 {
            self.context_prompt_tokens
        } else {
            self.input_tokens
                .saturating_add(self.cache_read_tokens)
                .saturating_add(self.cache_write_tokens)
        }
    }

    pub fn cache_read_tokens_last(self) -> u64 {
        if self.context_tokens > 0 || self.context_prompt_tokens > 0 {
            self.context_cache_read_tokens
        } else {
            self.cache_read_tokens
        }
    }

    pub fn cache_write_tokens_last(self) -> u64 {
        if self.context_tokens > 0 || self.context_prompt_tokens > 0 {
            self.context_cache_write_tokens
        } else {
            self.cache_write_tokens
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionTreeNode {
    pub entry: SessionEntry,
    pub children: Vec<SessionTreeNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchPoint {
    pub id: String,
    pub text: String,
    pub timestamp: u64,
}

#[derive(Debug, Clone)]
pub struct SessionManager {
    cwd: PathBuf,
    session_dir: PathBuf,
    custom_session_dir: Option<PathBuf>,
    file: Option<PathBuf>,
    persist: bool,
    flushed: bool,
    needs_separator: bool,
    header: SessionHeader,
    entries: Vec<SessionEntry>,
    leaf_id: Option<String>,
}

impl SessionManager {
    /// Start a new session for `cwd`. A custom directory overrides the
    /// per-project default under the qw data directory.
    pub fn new(cwd: &Path, custom_dir: Option<&Path>, persist: bool) -> Self {
        let cwd = cwd.to_owned();
        let session_dir = custom_dir
            .map(Path::to_owned)
            .unwrap_or_else(|| default_session_dir(&cwd));
        let id = session_id();
        let timestamp = now();
        let header = SessionHeader {
            kind: "session".into(),
            version: CURRENT_SESSION_VERSION,
            id: id.clone(),
            timestamp,
            cwd: cwd.to_string_lossy().into_owned(),
            parent_session: None,
        };
        let file = persist.then(|| session_dir.join(format!("{timestamp}_{id}.jsonl")));
        Self {
            cwd,
            session_dir: if persist { session_dir } else { PathBuf::new() },
            custom_session_dir: custom_dir.map(Path::to_owned),
            file,
            persist,
            flushed: false,
            needs_separator: false,
            header,
            entries: Vec::new(),
            leaf_id: None,
        }
    }

    /// Start a new session for `cwd`. A session that belongs to the private
    /// workspace used from the home directory works in a fresh workspace of
    /// its own instead of sharing one.
    pub fn start(
        cwd: &Path,
        custom_dir: Option<&Path>,
        persist: bool,
        data_dir: &Path,
    ) -> Result<Self> {
        let cwd = new_session_workspace(cwd, data_dir)?;
        Ok(Self::new(&cwd, custom_dir, persist))
    }

    pub fn in_memory(cwd: &Path) -> Self {
        Self::new(cwd, None, false)
    }

    pub fn open(path: &Path, custom_dir: Option<&Path>) -> Result<Self> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::open_with_fallback_cwd(path, custom_dir, &cwd)
    }

    /// Open a transcript using the caller's native cwd when the stored cwd is
    /// absent or shares the same persisted representation.
    pub fn open_with_fallback_cwd(
        path: &Path,
        custom_dir: Option<&Path>,
        cwd: &Path,
    ) -> Result<Self> {
        let path = path.to_owned();
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read session {}", path.display()))?;
        let mut lines = text
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.trim().is_empty());
        let (header_index, header_line) = lines.next().context("session file is empty")?;
        let header_line_number = header_index + 1;
        let header: SessionHeader = serde_json::from_str(header_line).with_context(|| {
            format!(
                "invalid session header in {} at line {header_line_number}",
                path.display()
            )
        })?;
        anyhow::ensure!(
            header.kind == "session" && !header.id.is_empty() && !header.id.contains(['/', '\\']),
            "not a qw session: {}",
            path.display()
        );
        anyhow::ensure!(
            header.version == CURRENT_SESSION_VERSION,
            "unsupported session version {} in {} (supported version: {CURRENT_SESSION_VERSION})",
            header.version,
            path.display()
        );
        let mut entries = Vec::new();
        let mut ids = HashMap::new();
        for (index, line) in lines {
            let line_number = index + 1;
            let entry: SessionEntry = serde_json::from_str(line).with_context(|| {
                format!(
                    "invalid session entry in {} at line {line_number}",
                    path.display()
                )
            })?;
            anyhow::ensure!(
                !entry.id.is_empty() && !entry.kind.is_empty(),
                "invalid session entry in {} at line {line_number}: id and kind must be nonempty",
                path.display()
            );
            anyhow::ensure!(
                ids.insert(entry.id.clone(), entries.len()).is_none(),
                "duplicate entry id in {} at line {line_number}: {}",
                path.display(),
                entry.id
            );
            entries.push(entry);
        }
        // A cycle has no root, so the tree would silently omit that entire
        // component. Check parent chains iteratively, allowing forward refs
        // and treating an absent parent as a root just like tree_children.
        let mut visited_by = vec![None; entries.len()];
        for start in 0..entries.len() {
            let mut current = Some(start);
            while let Some(index) = current {
                if let Some(previous) = visited_by[index] {
                    anyhow::ensure!(
                        previous != start,
                        "cyclic parent chain in {} at entry {}",
                        path.display(),
                        entries[index].id
                    );
                    break;
                }
                visited_by[index] = Some(start);
                current = entries[index]
                    .parent_id
                    .as_ref()
                    .and_then(|id| ids.get(id))
                    .copied();
            }
        }
        let cwd = if header.cwd.is_empty() || header.cwd == cwd.to_string_lossy() {
            cwd.to_owned()
        } else {
            PathBuf::from(&header.cwd)
        };
        // A session of the private workspace project never works in the shared
        // root itself.
        let data_dir = providers::default_data_dir();
        let cwd = if cwd == private_workspace_root(&data_dir) {
            new_private_workspace(&data_dir)?
        } else {
            cwd
        };
        let leaf_id = entries.last().map(|entry| entry.id.clone());
        let session_dir = custom_dir
            .map(Path::to_owned)
            .unwrap_or_else(|| default_session_dir(&cwd));
        Ok(Self {
            cwd,
            session_dir,
            custom_session_dir: custom_dir.map(Path::to_owned),
            file: Some(path),
            persist: true,
            flushed: true,
            needs_separator: !text.ends_with('\n'),
            header,
            entries,
            leaf_id,
        })
    }

    pub fn continue_recent(cwd: &Path, custom_dir: Option<&Path>) -> Result<Self> {
        match most_recent(cwd, custom_dir)? {
            Some(session) => Self::open_with_fallback_cwd(&session.path, custom_dir, cwd),
            None => Self::start(cwd, custom_dir, true, &providers::default_data_dir()),
        }
    }

    pub fn resolve(cwd: &Path, custom_dir: Option<&Path>, target: &str) -> Result<Self> {
        let path = PathBuf::from(target);
        if path.is_file() {
            return Self::open_with_fallback_cwd(&path, custom_dir, cwd);
        }
        anyhow::ensure!(!target.is_empty(), "session ID cannot be empty");
        let sessions = list(cwd, custom_dir, true, &providers::default_data_dir())?;
        let mut matches = sessions
            .iter()
            .filter(|session| session.id.starts_with(target));
        let mut exact_matches = sessions.iter().filter(|session| session.id == target);
        let session = if let Some(exact) = exact_matches.next() {
            anyhow::ensure!(
                exact_matches.next().is_none(),
                "ambiguous session ID: {target}; use a file path"
            );
            exact
        } else {
            let first = matches
                .next()
                .with_context(|| format!("session not found: {target}"))?;
            anyhow::ensure!(
                matches.next().is_none(),
                "ambiguous session ID: {target}; use a longer prefix or a file path"
            );
            first
        };
        Self::open_with_fallback_cwd(&session.path, custom_dir, cwd)
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    pub fn custom_session_dir(&self) -> Option<&Path> {
        self.custom_session_dir.as_deref()
    }

    pub fn is_persisted(&self) -> bool {
        self.persist
    }

    /// Drop this session's private workspace once nothing can reference it:
    /// the session was never saved and the workspace is empty. A workspace
    /// holding files is kept so nothing the tools wrote is lost.
    pub fn release_workspace(&self, data_dir: &Path) {
        if !self.entries.is_empty() || self.file.as_ref().is_some_and(|path| path.exists()) {
            return;
        }
        if is_private_workspace(&self.cwd, data_dir) {
            let _ = fs::remove_dir(&self.cwd);
        }
    }

    pub fn id(&self) -> &str {
        &self.header.id
    }

    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    pub fn is_new(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn name(&self) -> Option<String> {
        self.branch()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "session_info")
            .and_then(|entry| entry.name.clone())
            .filter(|name| !name.trim().is_empty())
    }

    pub fn chat_items(&self) -> Vec<ChatItem> {
        self.projected_items(true, false)
    }

    /// The live log serves both the renderer and provider replay. Include
    /// hidden prompts, tool boundaries and the model form of the checkpoint.
    pub fn chat_items_with_context(&self) -> Vec<ChatItem> {
        self.projected_items(true, true)
    }

    /// Model-visible history: the latest compaction summary is represented as a
    /// user message followed by the retained and newer messages.
    pub fn context_items(&self) -> Vec<ChatItem> {
        self.projected_items(false, true)
    }

    fn projected_items(&self, display: bool, include_context: bool) -> Vec<ChatItem> {
        let mut items = Vec::new();
        for entry in self.projected_entries(display, include_context) {
            let Some(item) = entry.message else { continue };
            if !display && !is_compaction_message(&item) {
                continue;
            }
            if !include_context && (item.is_replay_only() || matches!(item, ChatItem::Context(_))) {
                continue;
            }
            // UI system notices are never replayed. Pair the displayed
            // checkpoint with its hidden prompt in the live log only.
            if entry.is_compaction
                && include_context
                && let ChatItem::System { body, .. } = &item
            {
                items.push(ChatItem::Context(compaction_summary_text(body)));
            }
            items.push(item);
        }
        items
    }

    fn projected_entries(&self, display: bool, include_context: bool) -> Vec<ProjectedEntry> {
        let branch = self.branch();
        let Some(compaction) = branch
            .iter()
            .rposition(|entry| entry.kind == "compaction")
            .map(|index| &branch[index])
        else {
            return branch
                .into_iter()
                .filter(|entry| include_context || entry.kind != "context")
                .map(|entry| ProjectedEntry {
                    entry_id: entry.id.clone(),
                    message: entry.message.clone(),
                    is_compaction: false,
                })
                .collect();
        };
        let compaction_index = branch
            .iter()
            .position(|entry| entry.id == compaction.id)
            .unwrap_or(branch.len());
        let summary = compaction.summary.clone().unwrap_or_default();
        let mut entries = Vec::new();
        let summary_item = if display {
            ChatItem::System {
                name: "compaction".into(),
                params: format!(
                    "{} -> checkpoint",
                    compaction.tokens_before.unwrap_or_default()
                ),
                body: summary.clone(),
                timing: crate::chat::Timing::new(0, 0),
            }
        } else {
            ChatItem::User(compaction_summary_text(&summary))
        };
        entries.push(ProjectedEntry {
            entry_id: compaction.id.clone(),
            message: Some(summary_item),
            is_compaction: true,
        });

        let first_kept = compaction.first_kept_entry_id.as_deref();
        let mut keeping = first_kept.is_none();
        for entry in &branch[..compaction_index] {
            if Some(entry.id.as_str()) == first_kept {
                keeping = true;
            }
            if keeping && (include_context || entry.kind != "context") {
                entries.push(ProjectedEntry {
                    entry_id: entry.id.clone(),
                    message: if entry.kind == "compaction" {
                        None
                    } else {
                        entry.message.clone()
                    },
                    is_compaction: entry.kind == "compaction",
                });
            }
        }
        for entry in &branch[compaction_index + 1..] {
            if !include_context && entry.kind == "context" {
                continue;
            }
            entries.push(ProjectedEntry {
                entry_id: entry.id.clone(),
                message: if entry.kind == "compaction" {
                    None
                } else {
                    entry.message.clone()
                },
                is_compaction: entry.kind == "compaction",
            });
        }
        entries
    }

    /// System prompt snapshot taken at the latest compaction boundary, if any.
    /// A snapshot is only reused while the session is still on the model that
    /// produced it; model switches rebuild the prompt.
    pub fn compaction_system_prompt(&self) -> Option<String> {
        let entry = self.latest_compaction()?;
        match (
            entry.provider.as_deref(),
            entry.model_id.as_deref(),
            self.model(),
        ) {
            (Some(provider), Some(model_id), Some((current_provider, current_model)))
                if provider != current_provider || model_id != current_model =>
            {
                None
            }
            _ => entry.system_prompt.clone(),
        }
    }

    fn latest_compaction(&self) -> Option<&SessionEntry> {
        self.branch()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "compaction")
    }

    /// Prepare a compaction: pick a safe cut in the compacted projection and
    /// collect only the messages that would be dropped.
    pub fn prepare_compaction(&self, keep_tokens: u64) -> Option<CompactionPreparation> {
        let active = self.projected_entries(false, true);
        let previous = self.latest_compaction();
        let boundary_start = usize::from(previous.is_some());
        if active.len() <= boundary_start {
            return None;
        }
        // Replay groups an assistant message (even an empty one) with
        // its consecutive tool calls, ignoring display-only notices. Never
        // split a batch or detach calls from their signed reasoning.
        let mut cut_points = Vec::new();
        let mut in_response = false;
        for (index, entry) in active.iter().enumerate().skip(boundary_start) {
            let Some(item) = entry
                .message
                .as_ref()
                .filter(|item| is_compaction_message(item))
            else {
                continue;
            };
            if starts_model_turn(item)
                || matches!(item, ChatItem::Assistant(_))
                || (!in_response && matches!(item, ChatItem::ToolCall { .. }))
            {
                cut_points.push(index);
            }
            in_response = matches!(item, ChatItem::Assistant(_) | ChatItem::ToolCall { .. });
        }
        if cut_points.is_empty() {
            return None;
        }

        let mut accumulated = 0;
        let mut cut_index = cut_points[0];
        for index in (boundary_start..active.len()).rev() {
            let tokens = active[index]
                .message
                .as_ref()
                .filter(|message| is_compaction_message(message))
                .map(estimated_message_tokens)
                .unwrap_or(0);
            if tokens == 0 {
                continue;
            }
            accumulated += tokens;
            if accumulated >= keep_tokens {
                cut_index = cut_points
                    .iter()
                    .copied()
                    .find(|candidate| *candidate >= index)
                    .unwrap_or(*cut_points.last().unwrap());
                break;
            }
        }
        if accumulated < keep_tokens {
            // Not enough dropped history to summarize.
            return None;
        }

        // Classify the retained message before including any preceding
        // metadata (usage, model changes, etc.) in the retained suffix.
        let starts_turn = active[cut_index]
            .message
            .as_ref()
            .is_some_and(starts_model_turn);
        while cut_index > boundary_start {
            let previous_entry = &active[cut_index - 1];
            if previous_entry.is_compaction
                || previous_entry.message.as_ref().is_some_and(|item| {
                    is_compaction_message(item)
                        && (starts_turn || !matches!(item, ChatItem::Thinking(_)))
                })
            {
                break;
            }
            cut_index -= 1;
        }

        let turn_start = if starts_turn {
            None
        } else {
            (boundary_start..cut_index).rev().find(|index| {
                active[*index]
                    .message
                    .as_ref()
                    .is_some_and(starts_model_turn)
            })
        };
        let history_end = turn_start.unwrap_or(cut_index);
        let messages_to_summarize = active[boundary_start..history_end]
            .iter()
            .filter_map(|entry| entry.message.clone())
            .filter(is_compaction_message)
            .collect::<Vec<_>>();
        let turn_prefix_messages = turn_start
            .map(|start| {
                active[start..cut_index]
                    .iter()
                    .filter_map(|entry| entry.message.clone())
                    .filter(is_compaction_message)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if messages_to_summarize.is_empty() && turn_prefix_messages.is_empty() {
            return None;
        }
        let previous_details = previous.and_then(|entry| entry.details.clone());
        Some(CompactionPreparation {
            first_kept_entry_id: active[cut_index].entry_id.clone(),
            details: compaction::file_operations(
                previous_details.as_ref(),
                &messages_to_summarize,
                &turn_prefix_messages,
            ),
            messages_to_summarize,
            turn_prefix_messages,
            is_split_turn: turn_start.is_some(),
            tokens_before: self.context_tokens(),
            previous_summary: previous.and_then(|entry| entry.summary.clone()),
        })
    }

    pub fn model(&self) -> Option<(String, String)> {
        self.branch()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "model_change")
            .and_then(|entry| Some((entry.provider.clone()?, entry.model_id.clone()?)))
    }

    pub fn thinking_level(&self) -> Option<String> {
        self.branch()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "thinking_level_change")
            .and_then(|entry| entry.thinking_level.clone())
    }

    /// Index borrowed entries so browsing a long session doesn't clone tool
    /// output and image data, or require recursive traversal of the transcript.
    pub(crate) fn tree_children(&self) -> HashMap<Option<&str>, Vec<&SessionEntry>> {
        let ids = self
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<std::collections::HashSet<_>>();
        let mut children: HashMap<_, Vec<_>> = HashMap::new();
        for entry in &self.entries {
            let parent = entry.parent_id.as_deref().filter(|id| ids.contains(id));
            children.entry(parent).or_default().push(entry);
        }
        children
    }

    pub fn tree(&self) -> Vec<SessionTreeNode> {
        // Build in postorder, regardless of the order of records in the file.
        let children = self.tree_children();
        let mut pending = vec![(None, false)];
        let mut built = HashMap::new();
        while let Some((parent, visited)) = pending.pop() {
            let Some(entries) = children.get(&parent) else {
                continue;
            };
            if !visited {
                pending.push((parent, true));
                pending.extend(entries.iter().map(|entry| (Some(entry.id.as_str()), false)));
                continue;
            }
            let nodes = entries
                .iter()
                .map(|entry| SessionTreeNode {
                    entry: (*entry).clone(),
                    children: built.remove(&Some(entry.id.as_str())).unwrap_or_default(),
                })
                .collect();
            built.insert(parent, nodes);
        }
        built.remove(&None).unwrap_or_default()
    }

    pub fn effective_leaf_id(&self) -> Option<String> {
        self.branch()
            .into_iter()
            .rev()
            .find(|entry| entry.kind != "usage" && entry.kind != "agent_tree")
            .map(|entry| entry.id.clone())
    }

    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
    }

    /// The persisted subagent tree associated with the active branch, if any.
    pub fn agent_tree_id(&self) -> Option<String> {
        self.branch()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "agent_tree")
            .and_then(|entry| entry.agent_tree.clone())
    }

    pub fn all_agent_tree_ids(&self) -> Vec<String> {
        let mut ids = self
            .entries
            .iter()
            .filter_map(|entry| entry.agent_tree.clone())
            .collect::<Vec<_>>();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Start a fresh agent tree on the active branch.
    pub fn begin_agent_tree(&mut self) -> Result<String> {
        let tree_id = new_agent_tree_id();
        self.set_agent_tree_id(&tree_id)?;
        Ok(tree_id)
    }

    /// Point the active branch at a specific persisted agent tree.
    pub fn set_agent_tree_id(&mut self, tree_id: &str) -> Result<()> {
        let entry =
            SessionEntry::agent_tree(self.next_id(), self.leaf_id.clone(), tree_id.to_owned());
        self.append(entry)
    }

    /// Move the leaf directly to an entry, so the chat jumps to it without
    /// editing or re-issuing any message.
    pub fn jump_to(&mut self, entry_id: &str) -> Result<()> {
        self.branch_at(entry_id)
    }

    /// Move the leaf to an entry, returning editor text when navigating to a
    /// user message (which moves to its parent so the prompt can be re-edited).
    pub fn navigate_to(&mut self, entry_id: &str) -> Result<Option<String>> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.id == entry_id)
            .with_context(|| format!("entry not found: {entry_id}"))?;
        if let Some(ChatItem::User(text) | ChatItem::UserWithImages { text, .. }) = &entry.message {
            self.leaf_id = entry.parent_id.clone();
            return Ok(Some(text.clone()));
        }
        self.leaf_id = Some(entry.id.clone());
        Ok(None)
    }

    /// User prompts on the active path paired with the end of the response
    /// that followed each one. Branching at a point keeps the prompt and its
    /// full response instead of cutting right after the prompt.
    pub fn branch_points(&self) -> Vec<BranchPoint> {
        let branch = self.branch();
        let mut points = Vec::new();
        for (index, entry) in branch.iter().enumerate() {
            let Some(ChatItem::User(text) | ChatItem::UserWithImages { text, .. }) = &entry.message
            else {
                continue;
            };
            let mut end = index;
            for (offset, later) in branch.iter().enumerate().skip(index + 1) {
                if matches!(
                    later.message,
                    Some(ChatItem::User(_) | ChatItem::UserWithImages { .. })
                ) {
                    break;
                }
                end = offset;
            }
            points.push(BranchPoint {
                id: branch[end].id.clone(),
                text: text.lines().next().unwrap_or_default().to_owned(),
                timestamp: entry.timestamp,
            });
        }
        points
    }

    /// Move the leaf to an earlier entry. New entries become a child of it.
    pub fn branch_at(&mut self, entry_id: &str) -> Result<()> {
        anyhow::ensure!(
            self.entries.iter().any(|entry| entry.id == entry_id),
            "entry not found: {entry_id}"
        );
        self.leaf_id = Some(entry_id.to_owned());
        Ok(())
    }

    /// Copy the active path into a new session file rooted at `entry_id`.
    pub fn fork_at(
        &self,
        entry_id: &str,
        target_cwd: &Path,
        custom_dir: Option<&Path>,
    ) -> Result<Self> {
        let mut entries = self.branch_to(entry_id)?;
        let mut session = Self::new(target_cwd, custom_dir, self.persist);
        session.header.parent_session = self
            .file
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let owner_session_id = session.id().to_owned();
        let source_dir = self
            .file
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_owned);
        let target_dir = session
            .file
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_owned);
        let mut remap = HashMap::new();
        for entry in &mut entries {
            if let Some(old) = entry.agent_tree.clone() {
                let new = remap.entry(old).or_insert_with(new_agent_tree_id).clone();
                entry.agent_tree = Some(new);
            }
        }
        session.entries = entries;
        session.leaf_id = session.entries.last().map(|entry| entry.id.clone());
        if let (Some(source_dir), Some(target_dir)) = (source_dir.as_deref(), target_dir.as_deref())
        {
            let copied = (|| -> Result<()> {
                for (old, new) in &remap {
                    crate::subagents::clone_tree_files(
                        source_dir,
                        old,
                        target_dir,
                        new,
                        &owner_session_id,
                    )
                    .with_context(|| format!("failed to copy agent tree {old}"))?;
                }
                Ok(())
            })();
            if let Err(error) = copied {
                for new in remap.values() {
                    for path in crate::subagents::tree_file_paths(target_dir, new) {
                        let _ = fs::remove_file(path);
                    }
                }
                return Err(error);
            }
        }
        if let Err(error) = session.flush_all() {
            if let Some(target_dir) = target_dir.as_deref() {
                for new in remap.values() {
                    for path in crate::subagents::tree_file_paths(target_dir, new) {
                        let _ = fs::remove_file(path);
                    }
                }
            }
            return Err(error);
        }
        Ok(session)
    }

    /// Copy the whole active session into a new file.
    pub fn clone_current(&self, target_cwd: &Path, custom_dir: Option<&Path>) -> Result<Self> {
        match self.leaf_id.as_deref() {
            Some(leaf) => self.fork_at(leaf, target_cwd, custom_dir),
            None => {
                let mut session = Self::new(target_cwd, custom_dir, self.persist);
                session.flush_all()?;
                Ok(session)
            }
        }
    }

    fn branch_to(&self, entry_id: &str) -> Result<Vec<SessionEntry>> {
        let entries = self.path_to(entry_id);
        anyhow::ensure!(
            entries.last().is_some_and(|entry| entry.id == entry_id),
            "entry not found: {entry_id}"
        );
        Ok(entries.into_iter().cloned().collect())
    }

    fn flush_all(&mut self) -> Result<()> {
        if !self.persist {
            self.flushed = true;
            return Ok(());
        }
        let path = self.file.as_ref().context("session has no file path")?;
        let parent = path
            .parent()
            .context("session path has no parent directory")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("failed to stage session in {}", parent.display()))?;
        {
            let mut writer = std::io::BufWriter::new(&mut temporary);
            write_jsonl_record(&mut writer, &self.header)?;
            for entry in &self.entries {
                write_jsonl_record(&mut writer, entry)?;
            }
            writer.flush()?;
        }
        temporary.as_file().sync_all()?;
        temporary
            .persist_noclobber(path)
            .map_err(|error| error.error)
            .with_context(|| format!("failed to create session {}", path.display()))?;
        self.flushed = true;
        Ok(())
    }

    pub fn markdown(&self) -> String {
        let name = self.name().unwrap_or_else(|| "session".to_owned());
        let mut output = format!("# qw session: {name}\n\n");
        output.push_str(&format!("- id: `{}`\n", self.id()));
        output.push_str(&format!("- cwd: `{}`\n", self.cwd().display()));
        if let Some((provider, model)) = self.model() {
            output.push_str(&format!("- model: `{provider}/{model}`\n"));
        }
        if let Some(level) = self.thinking_level() {
            output.push_str(&format!("- thinking: `{level}`\n"));
        }
        output.push('\n');
        for item in self.chat_items() {
            match item {
                ChatItem::User(text) => output.push_str(&format!("## User\n\n{text}\n\n")),
                ChatItem::UserWithImages { text, images } => {
                    output.push_str(&format!("## User\n\n{text}\n\n"));
                    for (index, image) in images.iter().enumerate() {
                        output.push_str(&format!(
                            "![image {}: {}]\n\n",
                            index + 1,
                            image.mime_type
                        ));
                    }
                }
                ChatItem::Context(_) | ChatItem::Command(_) | ChatItem::ToolCallStream { .. } => {}
                ChatItem::Assistant(text) => {
                    output.push_str(&format!("## Assistant\n\n{text}\n\n"));
                }
                ChatItem::Thinking(thinking) => {
                    output.push_str(&format!("## Thinking\n\n{}\n\n", thinking.text));
                }
                ChatItem::System {
                    name, params, body, ..
                } => output.push_str(&format!("## System: {name}\n\n`{params}`\n\n{body}\n\n")),
                ChatItem::Error { source, body, .. } => {
                    output.push_str(&format!("## Error: {source}\n\n{body}\n\n"));
                }
                ChatItem::ToolCall {
                    name,
                    arguments,
                    result,
                    images,
                    ..
                } => {
                    let argument_fence = markdown_fence(&arguments);
                    let result_fence = markdown_fence(&result);
                    output.push_str(&format!(
                        "## Tool: {name}\n\nArguments:\n\n{argument_fence}text\n{arguments}\n{argument_fence}\n\nResult:\n\n{result_fence}text\n{result}\n{result_fence}\n\n"
                    ));
                    for (index, image) in images.iter().enumerate() {
                        output.push_str(&format!(
                            "![image {}: {}]\n\n",
                            index + 1,
                            image.mime_type
                        ));
                    }
                }
            }
        }
        output
    }

    pub fn export_path(&self) -> PathBuf {
        self.export_path_in(&providers::default_data_dir())
    }

    pub fn export_path_in(&self, data_dir: &Path) -> PathBuf {
        data_dir
            .join("exports")
            .join(format!("{}_{}.md", now(), self.id()))
    }

    pub fn usage_totals(&self) -> SessionUsage {
        let mut totals = SessionUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            context_tokens: 0,
            context_estimated: false,
            context_prompt_tokens: 0,
            context_cache_read_tokens: 0,
            context_cache_write_tokens: 0,
            cost_usd: 0.0,
            missed_tokens: 0,
            missed_cost: 0.0,
        };
        for usage in self.branch().into_iter().filter_map(|entry| entry.usage) {
            totals.input_tokens = totals.input_tokens.saturating_add(usage.input_tokens);
            totals.output_tokens = totals.output_tokens.saturating_add(usage.output_tokens);
            totals.cache_read_tokens = totals
                .cache_read_tokens
                .saturating_add(usage.cache_read_tokens);
            totals.cache_write_tokens = totals
                .cache_write_tokens
                .saturating_add(usage.cache_write_tokens);
            totals.cost_usd += usage.cost_usd;
            totals.missed_tokens = totals.missed_tokens.saturating_add(usage.missed_tokens);
            totals.missed_cost += usage.missed_cost;
        }
        totals
    }

    /// Baseline for cache-miss detection: (previous prompt tokens, cache was reported).
    /// Compaction starts a new prompt, so it clears the baseline.
    pub fn cache_baseline(&self) -> Option<(u64, bool)> {
        let branch = self.branch();
        let latest_usage = branch.iter().rposition(|entry| {
            entry
                .usage
                .is_some_and(|usage| usage.prompt_tokens() > 0 || usage.context_tokens() > 0)
        });
        let latest_compaction = branch.iter().rposition(|entry| entry.kind == "compaction");
        if let (Some(usage_index), Some(compaction_index)) = (latest_usage, latest_compaction)
            && compaction_index > usage_index
        {
            return None;
        }
        let usage = branch.get(latest_usage?)?.usage?;
        let prompt = usage.prompt_tokens();
        (prompt > 0).then_some((
            prompt,
            usage.cache_read_tokens_last() > 0 || usage.cache_write_tokens_last() > 0,
        ))
    }

    pub fn cache_hit_rate(&self) -> Option<f64> {
        let branch = self.branch();
        let latest_usage = branch.iter().rposition(|entry| {
            entry
                .usage
                .is_some_and(|usage| usage.prompt_tokens() > 0 || usage.context_tokens() > 0)
        })?;
        let latest_compaction = branch.iter().rposition(|entry| entry.kind == "compaction");
        if latest_compaction.is_some_and(|compaction| compaction > latest_usage) {
            return None;
        }
        let usage = branch[latest_usage].usage?;
        let prompt = usage.prompt_tokens();
        (prompt > 0).then(|| usage.cache_read_tokens_last() as f64 / prompt as f64 * 100.0)
    }

    pub fn total_cost(&self) -> f64 {
        let total = self
            .branch()
            .into_iter()
            .filter_map(|entry| entry.usage)
            .map(|usage| usage.cost_usd)
            .sum::<f64>();
        if total.is_finite() && total > 0.0 {
            total
        } else {
            0.0
        }
    }

    pub fn context_tokens(&self) -> u64 {
        self.context_usage().0
    }

    /// Tokens and whether they are estimated rather than provider-reported.
    pub(crate) fn context_usage(&self) -> (u64, bool) {
        let branch = self.branch();
        let latest_usage = branch
            .iter()
            .rposition(|entry| {
                entry
                    .usage
                    .is_some_and(|usage| usage.prompt_tokens() > 0 || usage.context_tokens() > 0)
            })
            .map(|index| (index, branch[index].usage.unwrap()));
        let latest_compaction = branch.iter().rposition(|entry| entry.kind == "compaction");
        let estimate = || {
            let mut tokens = estimated_context_tokens(&self.context_items());
            if let Some(prompt) = self.compaction_system_prompt() {
                tokens += (prompt.chars().count() as u64).div_ceil(4);
            }
            tokens
        };
        if let Some((index, usage)) = latest_usage
            && latest_compaction.is_none_or(|compaction| compaction < index)
        {
            return (usage.context_tokens(), usage.context_estimated);
        }
        let tokens = estimate();
        (tokens, tokens > 0)
    }

    pub fn append_compaction(
        &mut self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: u64,
        details: crate::compaction::CompactionDetails,
        system_prompt: Option<&str>,
    ) -> Result<()> {
        // A background summary may finish after navigation. An absent cut
        // would silently suppress every prior message on the new branch.
        anyhow::ensure!(!summary.trim().is_empty(), "empty compaction summary");
        anyhow::ensure!(
            self.branch()
                .iter()
                .any(|entry| entry.id == first_kept_entry_id),
            "compaction boundary is not on the active branch"
        );
        let mut entry = SessionEntry::compaction(
            self.next_id(),
            self.leaf_id.clone(),
            summary.to_owned(),
            first_kept_entry_id.to_owned(),
            tokens_before,
            details,
            system_prompt.map(str::to_owned),
        );
        if let Some((provider, model_id)) = self.model() {
            entry.provider = Some(provider);
            entry.model_id = Some(model_id);
        }
        self.append(entry)
    }

    pub fn append_usage(&mut self, usage: SessionUsage) -> Result<()> {
        // serde_json would encode non-finite floats as null, which cannot
        // be deserialized back into SessionUsage on the next launch.
        anyhow::ensure!(
            usage.cost_usd.is_finite() && usage.missed_cost.is_finite(),
            "non-finite session cost"
        );
        let entry = SessionEntry::usage(self.next_id(), self.leaf_id.clone(), usage);
        self.append(entry)
    }

    pub fn append_message(&mut self, message: ChatItem) -> Result<()> {
        if let ChatItem::Context(text) = &message {
            return self.append_context(text);
        }
        let entry = SessionEntry::message(self.next_id(), self.leaf_id.clone(), message);
        self.append(entry)
    }

    pub fn append_context(&mut self, text: &str) -> Result<()> {
        let entry = SessionEntry::context(self.next_id(), self.leaf_id.clone(), text.to_owned());
        self.append(entry)
    }

    pub fn append_model_change(&mut self, provider: &str, model_id: &str) -> Result<()> {
        let entry = SessionEntry::model_change(
            self.next_id(),
            self.leaf_id.clone(),
            provider.to_owned(),
            model_id.to_owned(),
        );
        self.append(entry)
    }

    pub fn append_thinking_level_change(&mut self, level: &str) -> Result<()> {
        let entry = SessionEntry::thinking_level_change(
            self.next_id(),
            self.leaf_id.clone(),
            level.to_owned(),
        );
        self.append(entry)
    }

    pub fn set_name(&mut self, name: &str) -> Result<()> {
        let name = name.replace(['\r', '\n'], " ").trim().to_owned();
        let entry = SessionEntry::session_info(self.next_id(), self.leaf_id.clone(), name);
        self.append(entry)
    }

    fn append(&mut self, entry: SessionEntry) -> Result<()> {
        let previous_leaf = self.leaf_id.replace(entry.id.clone());
        self.entries.push(entry);
        if let Err(error) = self.persist() {
            self.entries.pop();
            self.leaf_id = previous_leaf;
            return Err(error);
        }
        Ok(())
    }

    fn persist(&mut self) -> Result<()> {
        if !self.persist {
            return Ok(());
        }
        let path = self.file.as_ref().context("session has no file path")?;
        if !self.flushed {
            if !self.has_conversation() {
                return Ok(());
            }
            return self.flush_all();
        }
        let entry = self
            .entries
            .last()
            .context("session has no entry to save")?;
        let mut record = Vec::new();
        // JSONL accepts an unterminated final line. Separate it on the first
        // append rather than rewriting the file just to open it.
        if self.needs_separator {
            record.push(b'\n');
        }
        write_jsonl_record(&mut record, entry)?;
        let file = lock_session(path, &self.header.id, &self.header.cwd, true)?;
        append_record(file, |file| file.write_all(&record))
            .with_context(|| format!("failed to append session {}", path.display()))?;
        self.needs_separator = false;
        Ok(())
    }

    fn has_conversation(&self) -> bool {
        self.entries.iter().any(|entry| {
            entry.kind == "message"
                && matches!(
                    entry.message,
                    Some(
                        ChatItem::User(_)
                            | ChatItem::UserWithImages { .. }
                            | ChatItem::Assistant(_)
                    )
                )
        })
    }

    fn next_id(&self) -> String {
        let mut id = short_id();
        while self.entries.iter().any(|entry| entry.id == id) {
            id = short_id();
        }
        id
    }

    pub(crate) fn branch(&self) -> Vec<&SessionEntry> {
        let Some(leaf_id) = self.leaf_id.as_deref() else {
            return Vec::new();
        };
        self.path_to(leaf_id)
    }

    pub(crate) fn path_to(&self, leaf_id: &str) -> Vec<&SessionEntry> {
        let mut by_id = HashMap::with_capacity(self.entries.len());
        for entry in &self.entries {
            // Match the first entry if a malformed session contains duplicate IDs.
            by_id.entry(entry.id.as_str()).or_insert(entry);
        }
        let mut branch = Vec::new();
        let mut current = Some(leaf_id);
        while let Some(id) = current {
            // Removing each visited entry also stops traversal at a cycle.
            let Some(entry) = by_id.remove(id) else {
                break;
            };
            branch.push(entry);
            current = entry.parent_id.as_deref();
        }
        branch.reverse();
        branch
    }
}

// Serialize appends with archiving so a successful append cannot land
// between the gzip snapshot and unlinking the live file. Also reject stale
// picker entries before moving a workspace belonging to a different session.
fn lock_session(path: &Path, id: &str, cwd: &str, append: bool) -> Result<fs::File> {
    let mut file = OpenOptions::new()
        .read(true)
        .append(append)
        .open(path)
        .with_context(|| format!("failed to open session {}", path.display()))?;
    file.try_lock()
        .with_context(|| format!("failed to lock session {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata()?;
        let current = fs::metadata(path)?;
        anyhow::ensure!(
            (opened.dev(), opened.ino()) == (current.dev(), current.ino()),
            "session file was replaced: {}",
            path.display()
        );
    }
    let header = read_header(&file)
        .with_context(|| format!("invalid session header in {}", path.display()))?;
    anyhow::ensure!(
        header.id == id && header.cwd == cwd,
        "session changed: {}",
        path.display()
    );
    file.rewind()?;
    Ok(file)
}

// The in-memory append is rolled back on error. Roll back the disk copy
// under the same exclusive lock, including a partial final JSONL record.
fn append_record(
    mut file: fs::File,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
) -> Result<()> {
    let len = file.metadata()?.len();
    let result = write(&mut file).and_then(|()| file.sync_all());
    if let Err(error) = &result {
        file.set_len(len)
            .and_then(|()| file.sync_all())
            .with_context(|| format!("failed to roll back session append after {error}"))?;
    }
    // A concurrent fork can hold another reference until exec, even with
    // CLOEXEC. Closing just our handle would leave the next append locked.
    // An unlock error doesn't invalidate an already committed record.
    let _ = file.unlock();
    Ok(result?)
}

fn write_jsonl_record(writer: &mut impl Write, record: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *writer, record).context("failed to serialize session record")?;
    writer
        .write_all(b"\n")
        .context("failed to write session record")
}

fn markdown_fence(text: &str) -> String {
    let longest_run = text
        .as_bytes()
        .split(|&byte| byte != b'`')
        .map(<[u8]>::len)
        .max()
        .unwrap_or(0);
    "`".repeat((longest_run + 1).max(3))
}

pub fn default_sessions_root() -> PathBuf {
    providers::default_data_dir().join("sessions")
}

/// Root of the private workspaces that sessions started from the home
/// directory run in. Each of those sessions gets its own directory below it,
/// so no two sessions share workspace files.
pub fn private_workspace_root(data_dir: &Path) -> PathBuf {
    data_dir.join("workspace")
}

/// Whether `cwd` is one of the per-session private workspaces.
pub fn is_private_workspace(cwd: &Path, data_dir: &Path) -> bool {
    let root = private_workspace_root(data_dir);
    cwd.parent() == Some(root.as_path())
}

/// Private workspaces hold one session each, but they share the session and
/// archive directory of the root they belong to.
fn project_root(cwd: &Path, data_dir: &Path) -> PathBuf {
    if is_private_workspace(cwd, data_dir) {
        private_workspace_root(data_dir)
    } else {
        cwd.to_owned()
    }
}

/// Compare a stored session directory against a project, allowing for the way
/// a non-UTF-8 path was recorded in the transcript.
fn same_project(stored: &str, project: &Path, data_dir: &Path) -> bool {
    project_root(Path::new(stored), data_dir).to_string_lossy() == project.to_string_lossy()
}

fn project_directory_name(cwd: &Path, data_dir: &Path) -> String {
    let encoded_cwd = project_root(cwd, data_dir)
        .to_string_lossy()
        .trim_start_matches(['/', '\\'])
        .replace(['/', '\\', ':'], "-");
    format!("--{encoded_cwd}--")
}

pub fn default_session_dir(cwd: &Path) -> PathBuf {
    default_sessions_root().join(project_directory_name(cwd, &providers::default_data_dir()))
}

/// A new session that belongs to the private workspace project works in a
/// workspace of its own, never in the shared root.
fn new_session_workspace(cwd: &Path, data_dir: &Path) -> Result<PathBuf> {
    if cwd == private_workspace_root(data_dir) || is_private_workspace(cwd, data_dir) {
        new_private_workspace(data_dir)
    } else {
        Ok(cwd.to_owned())
    }
}

/// Create the private workspace for one session. The root is kept private to
/// the current user and refused when it is a link or shared directory.
fn new_private_workspace(data_dir: &Path) -> Result<PathBuf> {
    let path = private_workspace(data_dir)?;
    for _ in 0.. {
        let workspace = path.join(short_id());
        match create_private_dir(&workspace) {
            Ok(()) => return Ok(workspace),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to create workspace {}", workspace.display())
                });
            }
        }
    }
    unreachable!()
}

/// Create the workspace root when needed and return it.
fn private_workspace(data_dir: &Path) -> Result<PathBuf> {
    let path = private_workspace_root(data_dir);
    fs::create_dir_all(data_dir)
        .with_context(|| format!("failed to create data directory {}", data_dir.display()))?;
    if let Err(error) = create_private_dir(&path)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error)
            .with_context(|| format!("failed to create workspace {}", path.display()));
    }
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("failed to inspect workspace {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_dir(),
        "workspace is not a directory: {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "workspace must be private: {}",
            path.display()
        );
    }
    Ok(path)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Move a session into the compressed archive instead of deleting it. The
/// filename carries fallback metadata for archives whose header cannot be read.
pub fn archive(info: &SessionInfo, data_dir: &Path) -> Result<PathBuf> {
    let directory = data_dir
        .join("archive")
        .join(project_directory_name(Path::new(&info.cwd), data_dir));
    create_session_directory(&directory)?;
    let name = info
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&info.first_message);
    let stem = format!(
        "{}_{}_{}_{}_{}",
        info.created,
        info.modified,
        info.id,
        info.message_count,
        slugify(name)
    );
    let mut input = lock_session(&info.path, &info.id, &info.cwd, false)?;
    let temporary = tempfile::NamedTempFile::new_in(&directory)
        .with_context(|| format!("failed to create archive file in {}", directory.display()))?;
    {
        let mut encoder =
            flate2::write::GzEncoder::new(temporary.as_file(), flate2::Compression::default());
        std::io::copy(&mut input, &mut encoder).context("failed to compress session")?;
        encoder
            .finish()
            .context("failed to finish session archive")?;
    }
    input.rewind()?;
    let tree_ids = session_agent_tree_ids(&input)
        .with_context(|| format!("failed to inspect session {}", info.path.display()))?;
    let session_dir = info
        .path
        .parent()
        .context("session path has no parent directory")?
        .to_owned();
    let target = publish_session_file(temporary, &directory, &stem, ".jsonl.gz")?;
    let agents_dir = archive_agents_dir(&target);
    let staging = directory.join(format!(".agents-{}", session_id()));
    let mut live_files = Vec::new();
    let staged = (|| -> Result<()> {
        if tree_ids.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(&staging)
            .with_context(|| format!("failed to create {}", staging.display()))?;
        for tree_id in &tree_ids {
            anyhow::ensure!(
                crate::subagents::is_valid_tree_id(tree_id),
                "invalid agent tree id in session: {tree_id}"
            );
            let files = crate::subagents::tree_file_paths(&session_dir, tree_id);
            if files.is_empty() {
                let manifest = crate::subagents::empty_manifest_bytes(tree_id, &info.id)?;
                let path = staging.join(format!("{tree_id}.manifest.json"));
                fs::write(&path, manifest)
                    .with_context(|| format!("failed to stage {}", path.display()))?;
                continue;
            }
            let manifest_name = format!("{tree_id}.manifest.json");
            anyhow::ensure!(
                files.iter().any(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name == manifest_name)
                }),
                "agent tree {tree_id} is missing its manifest"
            );
            for file in files {
                let Some(name) = file.file_name() else {
                    continue;
                };
                fs::copy(&file, staging.join(name))
                    .with_context(|| format!("failed to archive {}", file.display()))?;
                live_files.push(file);
            }
            crate::subagents::validate_tree(&staging, tree_id, &info.id)?;
        }
        fs::rename(&staging, &agents_dir)
            .with_context(|| format!("failed to publish {}", agents_dir.display()))?;
        Ok(())
    })();
    if let Err(error) = staged {
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_file(&target);
        return Err(error);
    }
    // A session started from the home directory owns its private workspace,
    // so the workspace moves into the archive with the session.
    let workspace_dir = archive_workspace_dir(&target);
    let cwd = PathBuf::from(&info.cwd);
    let archived_workspace = is_private_workspace(&cwd, data_dir) && cwd.is_dir();
    if archived_workspace && let Err(error) = fs::rename(&cwd, &workspace_dir) {
        let _ = fs::remove_file(&target);
        if agents_dir.exists() {
            let _ = fs::remove_dir_all(&agents_dir);
        }
        return Err(error)
            .with_context(|| format!("failed to archive workspace {}", cwd.display()));
    }
    if let Err(error) = fs::remove_file(&info.path) {
        if archived_workspace {
            let _ = fs::rename(&workspace_dir, &cwd);
        }
        let _ = fs::remove_file(&target);
        if agents_dir.exists() {
            let _ = fs::remove_dir_all(&agents_dir);
        }
        return Err(error)
            .with_context(|| format!("failed to remove archived session {}", info.path.display()));
    }
    for file in live_files {
        let _ = fs::remove_file(file);
    }
    Ok(target)
}

fn slugify(name: &str) -> String {
    let mut slug = String::new();
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "session".to_owned()
    } else {
        slug.to_owned()
    }
}

fn session_agent_tree_ids(input: &fs::File) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for line in std::io::BufReader::new(input).lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line?) else {
            continue;
        };
        if let Some(tree_id) = value.get("agentTree").and_then(|value| value.as_str()) {
            anyhow::ensure!(
                crate::subagents::is_valid_tree_id(tree_id),
                "invalid agent tree id in session: {tree_id}"
            );
            ids.push(tree_id.to_owned());
        }
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

fn rewrite_session_agent_trees(path: &Path, remap: &HashMap<String, String>) -> Result<()> {
    if remap.is_empty() {
        return Ok(());
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read restored session {}", path.display()))?;
    let mut output = String::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut value: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("failed to parse restored session {}", path.display()))?;
        if let Some(object) = value.as_object_mut()
            && let Some(old) = object
                .get("agentTree")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            && let Some(new) = remap.get(&old)
        {
            object.insert("agentTree".into(), serde_json::Value::String(new.clone()));
        }
        output.push_str(&serde_json::to_string(&value)?);
        output.push('\n');
    }
    fs::write(path, output)
        .with_context(|| format!("failed to rewrite restored session {}", path.display()))
}

fn archive_sidecar(archive: &Path, kind: &str) -> PathBuf {
    let name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let stem = name.strip_suffix(".jsonl.gz").unwrap_or(name);
    archive.with_file_name(format!("{stem}.{kind}"))
}

// A dangling symlink still occupies the destination. Do not mistake
// permission or other lookup errors for an available name, either.
fn entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

/// Where a restored private workspace belongs: the directory recorded in the
/// transcript, unless something else already took it.
fn restored_workspace(recorded: &Path, data_dir: &Path) -> Result<PathBuf> {
    let root = private_workspace(data_dir)?;
    if is_private_workspace(recorded, data_dir) && !entry_exists(recorded)? {
        return Ok(recorded.to_owned());
    }
    for _ in 0.. {
        let workspace = root.join(short_id());
        if !entry_exists(&workspace)? {
            return Ok(workspace);
        }
    }
    unreachable!()
}

fn rewrite_session_cwd(path: &Path, cwd: &Path) -> Result<()> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read restored session {}", path.display()))?;
    let mut output = String::new();
    let mut rewritten = false;
    for line in text.lines() {
        if !rewritten && !line.trim().is_empty() {
            let mut header: SessionHeader = serde_json::from_str(line)
                .with_context(|| format!("failed to parse restored session {}", path.display()))?;
            header.cwd = cwd.to_string_lossy().into_owned();
            output.push_str(&serde_json::to_string(&header)?);
            rewritten = true;
        } else {
            output.push_str(line);
        }
        output.push('\n');
    }
    anyhow::ensure!(
        rewritten,
        "restored session has no header: {}",
        path.display()
    );
    fs::write(path, output)
        .with_context(|| format!("failed to rewrite restored session {}", path.display()))
}

pub(crate) fn archive_agents_dir(archive: &Path) -> PathBuf {
    archive_sidecar(archive, "agents")
}

/// Private workspace stored beside the session it belongs to.
pub(crate) fn archive_workspace_dir(archive: &Path) -> PathBuf {
    archive_sidecar(archive, "workspace")
}

fn publish_session_file(
    mut temporary: tempfile::NamedTempFile,
    directory: &Path,
    stem: &str,
    extension: &str,
) -> Result<PathBuf> {
    anyhow::ensure!(
        Path::new(stem).file_name().is_some_and(|name| name == stem),
        "invalid session filename: {stem}"
    );
    temporary.as_file().sync_all().with_context(|| {
        format!(
            "failed to sync staged session {}",
            temporary.path().display()
        )
    })?;
    for index in 0.. {
        let filename = if index == 0 {
            format!("{stem}{extension}")
        } else {
            format!("{stem}.{index}{extension}")
        };
        let target = directory.join(filename);
        // A failed restore or interrupted deletion can leave sidecars
        // without the gzip. Reusing that stem would attach another session's
        // workspace or delete its agent data on the next restore/delete.
        if extension == ".jsonl.gz"
            && (entry_exists(&archive_agents_dir(&target))?
                || entry_exists(&archive_workspace_dir(&target))?)
        {
            continue;
        }
        match temporary.persist_noclobber(&target) {
            Ok(_) => {
                sync_session_directory(directory)?;
                return Ok(target);
            }
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                temporary = error.file;
            }
            Err(error) => {
                return Err(error.error)
                    .with_context(|| format!("failed to publish session {}", target.display()));
            }
        }
    }
    unreachable!()
}

fn create_session_directory(directory: &Path) -> Result<()> {
    // Sync each new directory's entry as well as the eventual file's entry.
    let missing: Vec<&Path> = directory
        .ancestors()
        .take_while(|parent| !parent.as_os_str().is_empty() && !parent.is_dir())
        .collect();
    fs::create_dir_all(directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    for path in missing.into_iter().rev() {
        if let Some(parent) = path.parent() {
            sync_session_directory(parent)?;
        }
    }
    Ok(())
}

fn sync_session_directory(directory: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let directory = if directory.as_os_str().is_empty() {
            Path::new(".")
        } else {
            directory
        };
        fs::File::open(directory)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("failed to sync directory {}", directory.display()))?;
    }
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

/// List compressed archives, reading only their headers for authoritative
/// metadata. Archives without a stored cwd appear only in the global list.
pub fn list_archived(
    cwd: &Path,
    custom_dir: Option<&Path>,
    all: bool,
    data_dir: &Path,
) -> Result<Vec<SessionInfo>> {
    let root = data_dir.join("archive");
    // Archives are stored by project, not by their former live storage directory.
    let all_projects = all && custom_dir.is_none();
    let stored_project = project_root(cwd, data_dir);
    let directories = if all_projects {
        fs::read_dir(&root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .map(|entry| entry.path())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        vec![root.join(project_directory_name(cwd, data_dir))]
    };

    let mut archives = Vec::new();
    for directory in directories {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        // Without a stored cwd, an archive cannot be assigned to a specific
        // project: different projects can share the same encoded directory.
        let fallback_cwd = all_projects.then(|| {
            directory
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| format!("/{}", name.trim_matches('-').replace('-', "/")))
                .unwrap_or_else(|| cwd.to_string_lossy().into_owned())
        });
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(info) = archive_info(&path, fallback_cwd.as_deref())
                && (all_projects || same_project(&info.cwd, &stored_project, data_dir))
            {
                archives.push(info);
            }
        }
    }
    archives.sort_by_key(|session| std::cmp::Reverse(session.modified));
    Ok(archives)
}

fn archive_info(path: &Path, fallback_cwd: Option<&str>) -> Option<SessionInfo> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl.gz")?;
    let stem = stem
        .rsplit_once('.')
        .filter(|(_, suffix)| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
        .map_or(stem, |(stem, _)| stem);
    // Session IDs may contain underscores. Read the two timestamps from
    // the front and the count and slug (which never contain `_`) from the end.
    let (created, rest) = stem.split_once('_')?;
    let created = created.parse::<u64>().ok()?;
    let (modified, id, message_count, label) = if let Some((modified, tail)) = rest.split_once('_')
        && let Some((prefix, label)) = tail.rsplit_once('_')
        && let Some((id, count)) = prefix.rsplit_once('_')
    {
        (
            modified.parse::<u64>().ok()?,
            id.to_owned(),
            count.parse::<usize>().ok()?,
            label.to_owned(),
        )
    } else {
        (created, rest.to_owned(), 0, "archived session".to_owned())
    };
    let header = read_archive_header(path);
    let id = header
        .as_ref()
        .map(|header| header.id.clone())
        .unwrap_or(id);
    let created = header
        .as_ref()
        .map(|header| header.timestamp)
        .unwrap_or(created);
    let cwd = header
        .as_ref()
        .map(|header| header.cwd.as_str())
        .filter(|header_cwd| !header_cwd.is_empty())
        .or(fallback_cwd)?;
    Some(SessionInfo {
        path: path.to_owned(),
        id,
        cwd: cwd.to_owned(),
        name: Some(label.replace('-', " ")),
        created,
        // The header records creation time; the filename remains the only
        // source for the last modification time without reading every entry.
        modified,
        message_count,
        first_message: label.replace('-', " "),
        archived: true,
    })
}

fn read_archive_header(path: &Path) -> Option<SessionHeader> {
    let decoder = flate2::read::GzDecoder::new(fs::File::open(path).ok()?);
    read_header(decoder)
}

fn read_header(input: impl Read) -> Option<SessionHeader> {
    let mut reader = std::io::BufReader::new(input);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line.trim().is_empty() {
            continue;
        }
        let header: SessionHeader = serde_json::from_str(&line).ok()?;
        return (header.kind == "session"
            && header.version == CURRENT_SESSION_VERSION
            && !header.id.is_empty())
        .then_some(header);
    }
}

pub fn delete_archive(path: &Path) -> Result<()> {
    let sidecars = [archive_agents_dir(path), archive_workspace_dir(path)];
    fs::remove_file(path)
        .with_context(|| format!("failed to permanently delete {}", path.display()))?;
    for sidecar in sidecars {
        if sidecar.exists() {
            fs::remove_dir_all(&sidecar)
                .with_context(|| format!("failed to permanently delete {}", sidecar.display()))?;
        }
    }
    Ok(())
}

/// Restore an archive into the live session directory.
pub fn restore_archive(
    path: &Path,
    cwd: &Path,
    custom_dir: Option<&Path>,
    data_dir: &Path,
) -> Result<PathBuf> {
    let directory = custom_dir.map(Path::to_owned).unwrap_or_else(|| {
        data_dir
            .join("sessions")
            .join(project_directory_name(cwd, data_dir))
    });
    let input = fs::File::open(path)
        .with_context(|| format!("failed to open archive {}", path.display()))?;
    create_session_directory(&directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(&directory).with_context(|| {
        format!(
            "failed to stage restored session in {}",
            directory.display()
        )
    })?;
    {
        let mut decoder = flate2::read::MultiGzDecoder::new(input);
        std::io::copy(&mut decoder, &mut temporary)
            .with_context(|| format!("failed to decompress archive {}", path.display()))?;
    }
    let restored = SessionManager::open(temporary.path(), custom_dir)
        .with_context(|| format!("invalid transcript in archive {}", path.display()))?;
    let tree_ids = restored.all_agent_tree_ids();
    let sidecar = archive_agents_dir(path);
    let mut remap = HashMap::new();
    let mut staged_files = Vec::new();
    let mut staging_root = None;
    let staging_result = (|| -> Result<()> {
        if tree_ids.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(
            sidecar.is_dir(),
            "archive is missing its agent tree data for {}",
            path.display()
        );
        let root = tempfile::Builder::new()
            .prefix(".restore-agents-")
            .tempdir_in(&directory)
            .with_context(|| format!("failed to stage agent trees in {}", directory.display()))?
            .keep();
        staging_root = Some(root.clone());
        for old_id in &tree_ids {
            anyhow::ensure!(
                crate::subagents::is_valid_tree_id(old_id),
                "invalid agent tree id in session: {old_id}"
            );
            let manifest_name = format!("{old_id}.manifest.json");
            let manifest_source = sidecar.join(&manifest_name);
            anyhow::ensure!(
                manifest_source.is_file(),
                "archive is missing manifest for agent tree {old_id}"
            );
            let new_id = new_agent_tree_id();
            let prefix = format!("{old_id}.");
            let files = crate::subagents::tree_file_paths(&sidecar, old_id);
            for source in files {
                let Some(name) = source.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(suffix) = name.strip_prefix(&prefix) else {
                    continue;
                };
                let staged = root.join(format!("{new_id}.{suffix}"));
                fs::copy(&source, &staged).with_context(|| {
                    format!("failed to copy agent tree file {}", source.display())
                })?;
                if suffix == "manifest.json" {
                    crate::subagents::rewrite_tree_manifest_file(&staged, &new_id, restored.id())
                        .with_context(|| format!("failed to update agent tree {old_id}"))?;
                }
                staged_files.push((staged, directory.join(format!("{new_id}.{suffix}"))));
            }
            crate::subagents::validate_tree(&root, &new_id, restored.id())?;
            remap.insert(old_id.clone(), new_id);
        }
        rewrite_session_agent_trees(temporary.path(), &remap)
    })();
    if let Err(error) = staging_result {
        if let Some(root) = staging_root {
            let _ = fs::remove_dir_all(root);
        }
        return Err(error);
    }
    // Sessions started from the home directory carry their private workspace
    // in the archive. Restore it and point the transcript at it.
    let archived_workspace = archive_workspace_dir(path);
    let recorded_cwd = restored.cwd().to_owned();
    let workspace = if is_private_workspace(&recorded_cwd, data_dir) || archived_workspace.is_dir()
    {
        match restored_workspace(&recorded_cwd, data_dir).and_then(|workspace| {
            if workspace != recorded_cwd {
                rewrite_session_cwd(temporary.path(), &workspace)?;
            }
            Ok(workspace)
        }) {
            Ok(workspace) => Some(workspace),
            Err(error) => {
                if let Some(root) = staging_root {
                    let _ = fs::remove_dir_all(root);
                }
                return Err(error);
            }
        }
    } else {
        None
    };
    let stem = format!("{}_{}", restored.header.timestamp, restored.id());
    let target = match publish_session_file(temporary, &directory, &stem, ".jsonl") {
        Ok(target) => target,
        Err(error) => {
            if let Some(root) = staging_root {
                let _ = fs::remove_dir_all(root);
            }
            return Err(error);
        }
    };
    let mut restored_files = Vec::new();
    for (staged, final_path) in &staged_files {
        if let Err(error) = fs::rename(staged, final_path) {
            let _ = fs::remove_file(&target);
            for path in restored_files {
                let _ = fs::remove_file(path);
            }
            if let Some(root) = staging_root {
                let _ = fs::remove_dir_all(root);
            }
            return Err(error)
                .with_context(|| format!("failed to restore agent tree {}", final_path.display()));
        }
        restored_files.push(final_path.clone());
    }
    if let Some(root) = staging_root {
        let _ = fs::remove_dir_all(root);
    }
    if let Some(workspace) = workspace {
        let restored = if archived_workspace.is_dir() {
            fs::rename(&archived_workspace, &workspace)
                .with_context(|| format!("failed to restore workspace {}", workspace.display()))
        } else {
            create_private_dir(&workspace)
                .with_context(|| format!("failed to create workspace {}", workspace.display()))
        };
        if let Err(error) = restored {
            let _ = fs::remove_file(&target);
            for file in &restored_files {
                let _ = fs::remove_file(file);
            }
            return Err(error);
        }
    }
    fs::remove_file(path)
        .with_context(|| format!("failed to remove restored archive {}", path.display()))?;
    if sidecar.exists() {
        fs::remove_dir_all(&sidecar)
            .with_context(|| format!("failed to remove restored agents {}", sidecar.display()))?;
    }
    Ok(target)
}

/// Read an archived session back into memory (used by tests and recovery).
pub fn read_archive(path: &Path) -> Result<String> {
    let mut decoder = flate2::read::GzDecoder::new(fs::File::open(path)?);
    let mut output = String::new();
    decoder.read_to_string(&mut output)?;
    Ok(output)
}

pub fn list(
    cwd: &Path,
    custom_dir: Option<&Path>,
    all: bool,
    data_dir: &Path,
) -> Result<Vec<SessionInfo>> {
    let sessions_root = data_dir.join("sessions");
    let root = custom_dir
        .map(Path::to_owned)
        .unwrap_or_else(|| sessions_root.join(project_directory_name(cwd, data_dir)));
    let directories = if all && custom_dir.is_none() {
        fs::read_dir(sessions_root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .map(|entry| entry.path())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        vec![root]
    };

    let stored_project = project_root(cwd, data_dir);
    let mut sessions = Vec::new();
    for directory in directories {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_none_or(|extension| extension != "jsonl")
            {
                continue;
            }
            if let Some(info) = read_info(&path) {
                if !all && !same_project(&info.cwd, &stored_project, data_dir) {
                    continue;
                }
                sessions.push(info);
            }
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
    Ok(sessions)
}

pub fn most_recent(cwd: &Path, custom_dir: Option<&Path>) -> Result<Option<SessionInfo>> {
    Ok(
        list(cwd, custom_dir, false, &providers::default_data_dir())?
            .into_iter()
            .next(),
    )
}

fn read_info(path: &Path) -> Option<SessionInfo> {
    let manager = SessionManager::open(path, None).ok()?;
    let header = &manager.header;
    let message_count = manager
        .entries
        .iter()
        .filter(|entry| {
            entry.kind == "message" && !entry.message.as_ref().is_some_and(ChatItem::is_replay_only)
        })
        .count();
    let first_message = manager
        .entries
        .iter()
        .find_map(|entry| match &entry.message {
            Some(ChatItem::User(text) | ChatItem::UserWithImages { text, .. }) => {
                Some(text.lines().next().unwrap_or_default().to_owned())
            }
            _ => None,
        })
        .unwrap_or_else(|| "(no messages)".to_owned());
    let modified = manager
        .entries
        .iter()
        .map(|entry| entry.timestamp)
        .max()
        .unwrap_or(header.timestamp);
    Some(SessionInfo {
        path: path.to_owned(),
        id: header.id.clone(),
        cwd: header.cwd.clone(),
        name: manager.name(),
        created: header.timestamp,
        modified,
        message_count,
        first_message,
        archived: false,
    })
}

pub(crate) fn new_agent_tree_id() -> String {
    format!("tree-{}", session_id())
}

fn session_id() -> String {
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    format!("{nanos:016x}{counter:016x}")
}

fn short_id() -> String {
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    format!(
        "{:08x}",
        (nanos as u32) ^ ((nanos >> 32) as u32) ^ counter as u32
    )
}

fn estimated_message_tokens(item: &ChatItem) -> u64 {
    let chars = |text: &str| text.chars().count();
    let text_chars = match item {
        ChatItem::User(text)
        | ChatItem::UserWithImages { text, .. }
        | ChatItem::Context(text)
        | ChatItem::Assistant(text) => chars(text),
        // Remembered commands never reach the model.
        ChatItem::Command(_) => 0,
        ChatItem::Thinking(thinking) => chars(&thinking.text),
        ChatItem::System {
            name, params, body, ..
        } => chars(name) + 1 + chars(params) + 1 + chars(body),
        ChatItem::Error { source, body, .. } => chars(source) + 1 + chars(body),
        ChatItem::ToolCall {
            name,
            arguments,
            result,
            ..
        } => chars(name) + 1 + chars(arguments) + 1 + chars(result),
        ChatItem::ToolCallStream {
            name, arguments, ..
        } => chars(name) + 1 + chars(arguments),
    };
    let image_chars = item
        .images()
        .len()
        .saturating_mul(crate::images::ESTIMATED_IMAGE_CHARS);
    ((text_chars + image_chars) as u64).div_ceil(4)
}

fn estimated_context_tokens(items: &[ChatItem]) -> u64 {
    items.iter().map(estimated_message_tokens).sum()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(text: &str) -> ChatItem {
        ChatItem::User(text.into())
    }

    #[test]
    fn session_resolution_requires_a_unique_prefix_and_prefers_exact_ids() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for id in ["qw-test-abc", "qw-test-abcd"] {
            std::fs::write(
                cwd.join(format!("{id}.jsonl")),
                format!(r#"{{"type":"session","version":1,"id":"{id}","timestamp":1,"cwd":""}}"#),
            )
            .unwrap();
        }
        let resolve = |id| SessionManager::resolve(cwd, Some(cwd), id);
        assert!(resolve("").is_err());
        assert!(
            resolve("qw-test-ab")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert_eq!(resolve("qw-test-abc").unwrap().id(), "qw-test-abc");
        fs::copy(cwd.join("qw-test-abc.jsonl"), cwd.join("copy.jsonl")).unwrap();
        assert!(
            resolve("qw-test-abc")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
    }

    #[test]
    fn usage_is_reloadable_and_token_totals_saturate() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::new(dir.path(), Some(dir.path()), true);
        manager.append_message(message("hello")).unwrap();
        for usage in [
            SessionUsage {
                cost_usd: f64::INFINITY,
                ..Default::default()
            },
            SessionUsage {
                missed_cost: f64::NAN,
                ..Default::default()
            },
        ] {
            assert!(manager.append_usage(usage).is_err());
        }
        for _ in 0..2 {
            manager
                .append_usage(SessionUsage {
                    cache_read_tokens: u64::MAX,
                    cache_write_tokens: 1,
                    ..Default::default()
                })
                .unwrap();
        }
        let loaded = SessionManager::open(manager.file().unwrap(), None).unwrap();
        assert_eq!(loaded.entries.len(), 3);
        assert_eq!(loaded.usage_totals().cache_read_tokens, u64::MAX);
        assert_eq!(loaded.cache_baseline(), Some((u64::MAX, true)));
    }

    #[test]
    fn creates_lazily_persists_and_reloads() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut manager = SessionManager::new(&cwd, Some(&sessions), true);
        let path = manager.file().unwrap().to_owned();

        manager.append_thinking_level_change("high").unwrap();
        assert!(!path.exists());
        manager.append_message(message("hello")).unwrap();
        assert!(path.exists());

        manager
            .append_model_change("opencode-go", "kimi-k3")
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("hi".into()))
            .unwrap();
        manager
            .append_usage(SessionUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 2,
                cache_write_tokens: 1,
                context_tokens: 18,
                context_estimated: false,
                context_prompt_tokens: 13,
                context_cache_read_tokens: 2,
                context_cache_write_tokens: 1,
                cost_usd: 0.25,
                missed_tokens: 0,
                missed_cost: 0.0,
            })
            .unwrap();
        drop(manager);

        let loaded = SessionManager::open(&path, Some(&sessions)).unwrap();
        assert_eq!(loaded.chat_items().len(), 2);
        assert_eq!(loaded.thinking_level().as_deref(), Some("high"));
        assert_eq!(
            loaded.model(),
            Some(("opencode-go".into(), "kimi-k3".into()))
        );
        assert_eq!(loaded.total_cost(), 0.25);
        assert_eq!(loaded.context_tokens(), 18);
    }

    #[test]
    fn legacy_and_signed_thinking_entries_round_trip() {
        let legacy: ChatItem = serde_json::from_str(r#"{"Thinking":"old reasoning"}"#).unwrap();
        assert_eq!(
            legacy,
            ChatItem::Thinking(crate::chat::Thinking::new("old reasoning"))
        );
        assert_eq!(
            serde_json::to_string(&legacy).unwrap(),
            r#"{"Thinking":"old reasoning"}"#
        );

        let signed = ChatItem::Thinking(crate::chat::Thinking::with_replay(
            "plan",
            Some("signature".into()),
            "opencode-go",
            "deepseek-v4.1-flash",
        ));
        let encoded = serde_json::to_string(&signed).unwrap();
        assert_eq!(serde_json::from_str::<ChatItem>(&encoded).unwrap(), signed);
    }

    #[test]
    fn first_save_never_overwrites_an_existing_file_and_can_be_retried() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::new(directory.path(), Some(directory.path()), true);
        let path = session.file().unwrap().to_owned();
        fs::write(&path, "existing file").unwrap();

        assert!(session.append_message(message("first attempt")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "existing file");
        assert!(session.chat_items().is_empty());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        fs::remove_file(&path).unwrap();
        session.append_message(message("retry")).unwrap();
        assert_eq!(
            SessionManager::open(&path, None).unwrap().chat_items(),
            [message("retry")]
        );
    }

    #[test]
    fn appending_to_an_unterminated_session_preserves_the_final_record() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::new(directory.path(), Some(directory.path()), true);
        session.append_message(message("first")).unwrap();
        let path = session.file().unwrap();
        let text = fs::read_to_string(path).unwrap();
        fs::write(path, text.trim_end()).unwrap();
        let mut resumed = SessionManager::open(path, None).unwrap();
        resumed.append_message(message("second")).unwrap();
        resumed.append_message(message("third")).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 4);
        assert_eq!(
            SessionManager::open(path, None).unwrap().chat_items(),
            [message("first"), message("second"), message("third")]
        );
    }

    #[test]
    fn partial_append_is_rolled_back_and_retry_is_reloadable() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SessionManager::new(dir.path(), Some(dir.path()), true);
        session.append_message(message("first")).unwrap();
        let path = session.file().unwrap().to_owned();
        let file = lock_session(&path, session.id(), &session.header.cwd, true).unwrap();
        let _inherited_handle = file.try_clone().unwrap();
        assert!(
            append_record(file, |file| {
                file.write_all(b"{partial")?;
                Err(std::io::Error::other("out of space"))
            })
            .is_err()
        );
        session.append_message(message("retry")).unwrap();
        assert_eq!(
            SessionManager::open(&path, None).unwrap().chat_items(),
            [message("first"), message("retry")]
        );
    }

    #[test]
    fn stale_session_cannot_append_to_or_archive_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SessionManager::new(dir.path(), Some(dir.path()), true);
        session.append_message(message("first")).unwrap();
        let info = read_info(session.file().unwrap()).unwrap();
        let mut replacement = SessionManager::new(dir.path(), Some(dir.path()), true);
        replacement.append_message(message("replacement")).unwrap();
        fs::copy(replacement.file().unwrap(), &info.path).unwrap();
        assert!(session.append_message(message("stale")).is_err());
        assert!(archive(&info, dir.path()).is_err());
        assert_eq!(
            SessionManager::open(&info.path, None).unwrap().chat_items(),
            [message("replacement")]
        );
    }

    #[test]
    fn duplicate_session_entry_ids_are_rejected_before_tree_navigation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("duplicate.jsonl");
        fs::write(
            &path,
            r#"{"type":"session","version":1,"id":"session-id","timestamp":1,"cwd":"/tmp"}
{"type":"message","id":"loop","timestamp":2}
{"type":"message","id":"loop","parentId":"loop","timestamp":3}"#,
        )
        .unwrap();
        assert!(
            SessionManager::open(&path, None)
                .unwrap_err()
                .to_string()
                .contains("duplicate entry id")
        );
    }

    #[test]
    fn open_rejects_parent_cycles_but_allows_forward_references() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tree.jsonl");
        let text = r#"{"type":"session","version":1,"id":"session-id","timestamp":1,"cwd":"/tmp"}
{"type":"message","id":"a","parentId":"b","timestamp":2}
{"type":"message","id":"b","parentId":"a","timestamp":3}"#;
        fs::write(&path, text).unwrap();
        assert!(
            SessionManager::open(&path, None)
                .unwrap_err()
                .to_string()
                .contains("cyclic parent")
        );
        fs::write(
            &path,
            text.replace(r#""parentId":"a""#, r#""parentId":null"#),
        )
        .unwrap();
        let session = SessionManager::open(&path, None).unwrap();
        assert_eq!(session.tree()[0].children[0].entry.id, "a");
    }

    #[test]
    fn open_reports_malformed_entry_path_and_line() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("malformed.jsonl");
        fs::write(
            &path,
            concat!(
                r#"{"type":"session","version":1,"id":"session-id","timestamp":1,"cwd":"/tmp"}"#,
                "\n",
                r#"{"type":"message","id":"entry-id","parentId":null,"timestamp":2}"#,
                "\n",
                "{not json}\n"
            ),
        )
        .unwrap();

        let error = SessionManager::open(&path, None).unwrap_err().to_string();
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("line 3"), "{error}");
    }

    #[test]
    fn open_rejects_unsupported_header_version() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("future.jsonl");
        fs::write(
            &path,
            r#"{"type":"session","version":2,"id":"session-id","timestamp":1,"cwd":"/tmp"}
"#,
        )
        .unwrap();

        let error = SessionManager::open(&path, None).unwrap_err().to_string();
        assert!(error.contains("unsupported session version 2"), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
    }

    #[test]
    fn branches_forks_clones_and_exports() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut manager = SessionManager::new(&cwd, Some(&sessions), true);
        manager
            .append_message(ChatItem::User("first".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("first reply".into()))
            .unwrap();
        manager
            .append_message(ChatItem::User("second".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("second reply".into()))
            .unwrap();

        let markdown = manager.markdown();
        assert!(markdown.contains("qw session"));
        assert!(markdown.contains("second reply"));

        let points = manager.branch_points();
        assert_eq!(points.len(), 2);
        manager.branch_at(&points[0].id).unwrap();
        assert_eq!(
            manager
                .chat_items()
                .into_iter()
                .filter_map(|item| match item {
                    ChatItem::User(text) | ChatItem::Assistant(text) => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            ["first", "first reply"]
        );

        let forked = manager
            .fork_at(&points[0].id, &cwd, Some(&sessions))
            .unwrap();
        assert_eq!(forked.chat_items().len(), 2);
        assert!(forked.file().unwrap().exists());
        assert!(forked.file().unwrap() != manager.file().unwrap());

        let cloned = manager.clone_current(&cwd, Some(&sessions)).unwrap();
        assert!(cloned.file().unwrap().exists());
    }

    #[test]
    fn markdown_tool_blocks_use_fences_longer_than_their_contents() {
        let mut manager = SessionManager::in_memory(Path::new("."));
        let arguments = "list fences:\n```";
        let result = "```md\n# example\n   ````\n```";
        manager
            .append_message(ChatItem::ToolCall {
                id: "call".into(),
                name: "example".into(),
                arguments: arguments.into(),
                result: result.into(),
                images: Vec::new(),
                is_error: false,
                timing: crate::chat::Timing::new(0, 0),
            })
            .unwrap();

        assert!(manager.markdown().contains(&format!(
            "Arguments:\n\n````text\n{arguments}\n````\n\nResult:\n\n`````text\n{result}\n`````\n\n"
        )));
    }

    #[test]
    fn branch_stops_at_a_repeated_parent() {
        let mut manager = SessionManager::in_memory(Path::new("."));
        for (id, parent) in [("first", "second"), ("second", "first"), ("leaf", "second")] {
            manager
                .append(SessionEntry::message(
                    id.into(),
                    Some(parent.into()),
                    message(id),
                ))
                .unwrap();
        }

        assert_eq!(
            manager
                .branch()
                .into_iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "leaf"]
        );
        assert_eq!(manager.branch_to("leaf").unwrap().len(), 3);
        for entry in &mut manager.entries {
            entry.kind = "usage".into();
        }
        assert_eq!(manager.effective_leaf_id(), None);
    }

    #[test]
    fn estimated_message_tokens_count_characters_and_field_separators() {
        let item = ChatItem::System {
            name: "é".into(),
            params: "文".into(),
            body: "🦀".into(),
            timing: crate::chat::Timing::new(0, 0),
        };
        assert_eq!(estimated_message_tokens(&item), 2);
    }

    #[test]
    fn archiving_compresses_instead_of_deleting() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let data = directory.path().join("data");
        let mut manager = SessionManager::new(&cwd, Some(&sessions), true);
        manager
            .append_message(ChatItem::User("keep me".into()))
            .unwrap();
        let path = manager.file().unwrap().to_owned();
        let original = std::fs::read_to_string(&path).unwrap();
        let info = list(&cwd, Some(&sessions), false, &providers::default_data_dir())
            .unwrap()
            .remove(0);

        let archived = archive(&info, &data).unwrap();
        assert!(!path.exists());
        assert!(archived.exists());
        assert_eq!(
            archived.extension().and_then(|value| value.to_str()),
            Some("gz")
        );
        assert_eq!(read_archive(&archived).unwrap(), original);
        let listed = list_archived(&cwd, None, false, &data).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].message_count, 1);
        assert!(listed[0].archived);

        let restored_sessions = directory.path().join("restored").join("sessions");
        let restored = restore_archive(&archived, &cwd, Some(&restored_sessions), &data).unwrap();
        assert_eq!(fs::read_to_string(restored).unwrap(), original);
        assert!(!archived.exists());
        assert_eq!(
            list(
                &cwd,
                Some(&restored_sessions),
                false,
                &providers::default_data_dir()
            )
            .unwrap()
            .len(),
            1
        );
    }

    #[test]
    fn creates_a_private_workspace_per_session() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("qw");
        let first = new_private_workspace(&data).unwrap();
        let second = new_private_workspace(&data).unwrap();
        let root = private_workspace_root(&data);
        assert_eq!(first.parent(), Some(root.as_path()));
        assert_ne!(first, second);
        assert!(is_private_workspace(&first, &data));
        assert!(!is_private_workspace(&root, &data));
        assert!(!is_private_workspace(&data, &data));
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(root.metadata().unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(
                first.metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
            fs::remove_dir_all(&root).unwrap();
            symlink(directory.path(), &root).unwrap();
            assert!(new_private_workspace(&data).is_err());
        }
    }

    #[test]
    fn private_workspaces_share_one_project_and_archive_with_their_session() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("qw");
        let root = private_workspace_root(&data);
        let project = data
            .join("sessions")
            .join(project_directory_name(&root, &data));
        let first = new_private_workspace(&data).unwrap();
        let second = new_private_workspace(&data).unwrap();
        let mut one = SessionManager::new(&first, Some(&project), true);
        one.append_message(message("first")).unwrap();
        let mut two = SessionManager::new(&second, Some(&project), true);
        two.append_message(message("second")).unwrap();
        fs::write(first.join("notes.txt"), "kept").unwrap();

        // Every private workspace session is listed under the workspace root.
        for cwd in [&first, &second, &root] {
            let listed = list(cwd, Some(&project), false, &data).unwrap();
            assert_eq!(listed.len(), 2, "listing for {}", cwd.display());
        }
        let info = list(&root, Some(&project), false, &data)
            .unwrap()
            .into_iter()
            .find(|info| Path::new(&info.cwd) == first)
            .unwrap();

        let archived = archive(&info, &data).unwrap();
        assert!(
            archived.starts_with(
                data.join("archive")
                    .join(project_directory_name(&root, &data))
            )
        );
        let sidecar = archive_workspace_dir(&archived);
        assert!(
            !first.exists(),
            "the archived workspace leaves the live root"
        );
        assert_eq!(
            fs::read_to_string(sidecar.join("notes.txt")).unwrap(),
            "kept"
        );
        let listed = list_archived(&root, Some(&project), false, &data).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(Path::new(&listed[0].cwd), first);

        let restored = restore_archive(&archived, &first, Some(&project), &data).unwrap();
        assert!(!sidecar.exists());
        assert_eq!(fs::read_to_string(first.join("notes.txt")).unwrap(), "kept");
        let reopened = SessionManager::open(&restored, Some(&project)).unwrap();
        assert_eq!(reopened.cwd(), first);
        assert_eq!(list(&root, Some(&project), false, &data).unwrap().len(), 2);
    }

    #[test]
    fn restore_recreates_a_missing_private_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("qw");
        let root = private_workspace_root(&data);
        let project = data
            .join("sessions")
            .join(project_directory_name(&root, &data));
        let workspace = new_private_workspace(&data).unwrap();
        let mut manager = SessionManager::new(&workspace, Some(&project), true);
        manager.append_message(message("keep me")).unwrap();
        let info = list(&root, Some(&project), false, &data).unwrap().remove(0);
        let archived = archive(&info, &data).unwrap();
        fs::remove_dir_all(archive_workspace_dir(&archived)).unwrap();

        let restored = restore_archive(&archived, &workspace, Some(&project), &data).unwrap();
        assert!(workspace.is_dir(), "the workspace is recreated empty");
        assert_eq!(fs::read_dir(&workspace).unwrap().count(), 0);
        assert_eq!(
            SessionManager::open(&restored, Some(&project))
                .unwrap()
                .cwd(),
            workspace
        );
    }

    #[test]
    fn restore_moves_the_workspace_when_the_recorded_directory_is_taken() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("qw");
        let root = private_workspace_root(&data);
        let project = data
            .join("sessions")
            .join(project_directory_name(&root, &data));
        let workspace = new_private_workspace(&data).unwrap();
        let mut manager = SessionManager::new(&workspace, Some(&project), true);
        manager.append_message(message("keep me")).unwrap();
        let info = list(&root, Some(&project), false, &data).unwrap().remove(0);
        let archived = archive(&info, &data).unwrap();
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("mine.txt"), "user").unwrap();

        let restored = restore_archive(&archived, &workspace, Some(&project), &data).unwrap();
        let reopened = SessionManager::open(&restored, Some(&project)).unwrap();
        assert_ne!(reopened.cwd(), workspace);
        assert!(is_private_workspace(reopened.cwd(), &data));
        assert!(reopened.cwd().is_dir());
        assert_eq!(
            fs::read_to_string(workspace.join("mine.txt")).unwrap(),
            "user"
        );
    }

    #[test]
    fn regular_session_archives_carry_no_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let data = directory.path().join("qw");
        let project = data
            .join("sessions")
            .join(project_directory_name(&cwd, &data));
        let mut manager = SessionManager::new(&cwd, Some(&project), true);
        manager.append_message(message("keep me")).unwrap();
        let info = list(&cwd, Some(&project), false, &data).unwrap().remove(0);

        let archived = archive(&info, &data).unwrap();
        assert!(!archive_workspace_dir(&archived).exists());
        let restored = restore_archive(&archived, &cwd, Some(&project), &data).unwrap();
        assert!(restored.is_file());
        assert!(!cwd.join("workspace").exists());
    }

    #[test]
    fn deleting_an_archive_removes_the_archived_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("qw");
        let root = private_workspace_root(&data);
        let project = data
            .join("sessions")
            .join(project_directory_name(&root, &data));
        let workspace = new_private_workspace(&data).unwrap();
        fs::write(workspace.join("notes.txt"), "kept").unwrap();
        let mut manager = SessionManager::new(&workspace, Some(&project), true);
        manager.append_message(message("keep me")).unwrap();
        let info = list(&root, Some(&project), false, &data).unwrap().remove(0);
        let archived = archive(&info, &data).unwrap();
        let sidecar = archive_workspace_dir(&archived);
        assert!(sidecar.is_dir());

        delete_archive(&archived).unwrap();
        assert!(!archived.exists());
        assert!(!sidecar.exists());
        assert!(!workspace.exists());
    }

    #[test]
    fn archives_with_underscores_in_the_session_id_remain_listable() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        let mut manager = SessionManager::new(cwd, Some(cwd), true);
        manager.header.id = "imported_session_123".into();
        manager.append_message(message("hello world")).unwrap();
        let info = read_info(manager.file().unwrap()).unwrap();
        archive(&info, cwd).unwrap();
        let listed = list_archived(cwd, None, false, cwd).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, manager.id());
        assert_eq!(listed[0].message_count, 1);
        assert_eq!(listed[0].first_message, "hello world");
    }

    #[test]
    fn archive_and_restore_collisions_keep_both_sessions_listable() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let data = directory.path().join("data");
        let mut manager = SessionManager::new(&cwd, Some(&sessions), true);
        manager.set_name("same name").unwrap();
        manager.append_message(message("first copy")).unwrap();
        let path = manager.file().unwrap();
        let original = fs::read_to_string(path).unwrap();
        let different = original.replace("first copy", "second copy");
        let first = archive(&read_info(path).unwrap(), &data).unwrap();
        fs::write(path, &different).unwrap();
        let second = archive(&read_info(path).unwrap(), &data).unwrap();

        let first_name = first.file_name().unwrap().to_str().unwrap();
        let archive_stem = first_name.strip_suffix(".jsonl.gz").unwrap();
        assert_eq!(
            second,
            first.with_file_name(format!("{archive_stem}.1.jsonl.gz"))
        );
        assert_eq!(read_archive(&first).unwrap(), original);
        assert_eq!(read_archive(&second).unwrap(), different);
        let archived = list_archived(&cwd, None, false, &data).unwrap();
        assert_eq!(archived.len(), 2);
        assert!(
            archived
                .iter()
                .all(|info| info.name.as_deref() == Some("same name"))
        );

        let restored_first = restore_archive(&first, &cwd, Some(&sessions), &data).unwrap();
        let restored_second = restore_archive(&second, &cwd, Some(&sessions), &data).unwrap();
        assert_eq!(restored_first, path);
        let live_stem = path.file_stem().unwrap().to_str().unwrap();
        assert_eq!(
            restored_second,
            path.with_file_name(format!("{live_stem}.1.jsonl"))
        );
        assert_eq!(fs::read_to_string(restored_first).unwrap(), original);
        assert_eq!(fs::read_to_string(restored_second).unwrap(), different);
        assert_eq!(
            list(&cwd, Some(&sessions), false, &providers::default_data_dir())
                .unwrap()
                .len(),
            2
        );
        assert!(!first.exists());
        assert!(!second.exists());
    }

    #[test]
    fn archive_never_adopts_or_deletes_orphaned_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut session = SessionManager::new(cwd, Some(cwd), true);
        session.append_message(message("hello")).unwrap();
        let info = read_info(session.file().unwrap()).unwrap();
        let original = archive(&info, cwd).unwrap();
        restore_archive(&original, cwd, Some(cwd), cwd).unwrap();

        for sidecar in [
            archive_workspace_dir(&original),
            archive_agents_dir(&original),
        ] {
            fs::create_dir(&sidecar).unwrap();
            let saved = sidecar.join("saved");
            fs::write(&saved, "keep me").unwrap();
            let replacement = archive(&info, cwd).unwrap();
            assert_ne!(replacement, original);
            restore_archive(&replacement, cwd, Some(cwd), cwd).unwrap();
            assert_eq!(fs::read_to_string(saved).unwrap(), "keep me");
            fs::remove_dir_all(sidecar).unwrap();
        }
    }

    #[test]
    fn restore_rejects_invalid_transcripts_and_truncated_gzip_without_publishing() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let data = directory.path().join("data");
        let mut manager = SessionManager::new(&cwd, Some(&sessions), true);
        manager.append_message(message("keep me")).unwrap();
        let path = manager.file().unwrap();
        let info = read_info(path).unwrap();
        let original = fs::read_to_string(path).unwrap();
        fs::write(path, format!("{original}{{not json}}\n")).unwrap();
        let malformed = archive(&info, &data).unwrap();
        fs::write(path, original).unwrap();
        let truncated = archive(&info, &data).unwrap();
        let mut gzip = fs::read(&truncated).unwrap();
        gzip.pop().unwrap();
        fs::write(&truncated, gzip).unwrap();

        for (path, expected_error) in [
            (malformed, "invalid transcript in archive"),
            (truncated, "failed to decompress archive"),
        ] {
            let original = fs::read(&path).unwrap();
            let error = restore_archive(&path, &cwd, Some(&sessions), &data)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected_error), "{error}");
            assert_eq!(fs::read(&path).unwrap(), original);
            assert_eq!(fs::read_dir(&sessions).unwrap().count(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn continue_preserves_a_project_path_with_non_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory
            .path()
            .join(std::ffi::OsStr::from_bytes(b"project-\xff"));
        let sessions = directory.path().join("sessions");
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session.append_message(message("keep me")).unwrap();
        assert_eq!(
            list(&cwd, Some(&sessions), false, &providers::default_data_dir())
                .unwrap()
                .len(),
            1
        );
        let resumed = SessionManager::continue_recent(&cwd, Some(&sessions)).unwrap();
        assert_eq!(resumed.id(), session.id());
        assert_eq!(resumed.cwd(), cwd);
    }

    #[test]
    fn project_listings_use_stored_cwd_when_directories_collide() {
        let directory = tempfile::tempdir().unwrap();
        let hyphen = directory.path().join("work/a-b");
        let nested = directory.path().join("work/a/b");
        let data_dir = directory.path();
        let sessions = data_dir
            .join("sessions")
            .join(project_directory_name(&hyphen, data_dir));
        let data = data_dir.join("data");
        assert_eq!(
            sessions,
            data_dir
                .join("sessions")
                .join(project_directory_name(&nested, data_dir))
        );
        for cwd in [&hyphen, &nested] {
            let mut manager = SessionManager::new(cwd, Some(&sessions), true);
            manager.append_message(message("keep me")).unwrap();
        }

        assert_eq!(list(&hyphen, None, true, data_dir).unwrap().len(), 2);
        assert_eq!(
            list(&hyphen, Some(&sessions), true, data_dir)
                .unwrap()
                .len(),
            2
        );
        for cwd in [&hyphen, &nested] {
            for custom in [None, Some(sessions.as_path())] {
                let listed = list(cwd, custom, false, data_dir).unwrap();
                assert_eq!(listed.len(), 1);
                assert_eq!(Path::new(&listed[0].cwd), cwd);
            }
        }
        let archive_dir = data
            .join("archive")
            .join(project_directory_name(&hyphen, &data));
        for info in list(&hyphen, Some(&sessions), true, data_dir).unwrap() {
            let path = archive(&info, &data).unwrap();
            assert_eq!(path.parent(), Some(archive_dir.as_path()));
        }
        fs::write(archive_dir.join("1_unreadable.jsonl.gz"), "not gzip").unwrap();

        for cwd in [&hyphen, &nested] {
            for (custom, all) in [
                (None, false),
                (Some(sessions.as_path()), false),
                (Some(sessions.as_path()), true),
            ] {
                let listed = list_archived(cwd, custom, all, &data).unwrap();
                assert_eq!(listed.len(), 1);
                assert_eq!(Path::new(&listed[0].cwd), cwd);
            }
        }
        let all = list_archived(&hyphen, None, true, &data).unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|info| info.id == "unreadable"));
    }

    #[test]
    fn all_projects_archive_listing_uses_header_cwd_with_hyphens() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project-with-hyphens");
        let sessions = directory.path().join("sessions");
        let data = directory.path().join("data");
        let mut manager = SessionManager::new(&cwd, Some(&sessions), true);
        manager.append_message(message("keep me")).unwrap();
        let info = list(&cwd, Some(&sessions), false, &providers::default_data_dir())
            .unwrap()
            .remove(0);
        archive(&info, &data).unwrap();

        let listed = list_archived(directory.path(), None, true, &data).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].cwd, cwd.to_string_lossy());
        assert_eq!(listed[0].id, info.id);
        assert_eq!(listed[0].created, info.created);
    }

    #[test]
    fn compaction_projects_summary_and_retained_messages() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut manager = SessionManager::new(&cwd, Some(&sessions), true);
        manager
            .append_message(ChatItem::User("old prompt".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("old reply".into()))
            .unwrap();
        manager
            .append_message(ChatItem::User("recent prompt".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("recent reply".into()))
            .unwrap();
        let preparation = manager.prepare_compaction(5).unwrap();
        manager
            .append_compaction(
                "checkpoint summary",
                &preparation.first_kept_entry_id,
                preparation.tokens_before,
                preparation.details,
                Some("system prompt"),
            )
            .unwrap();

        let chat = manager.chat_items();
        assert!(
            matches!(&chat[0], ChatItem::System { name, body, .. } if name == "compaction" && body == "checkpoint summary")
        );
        assert!(
            chat.iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "recent prompt"))
        );

        let context = manager.context_items();
        assert!(matches!(&context[0], ChatItem::User(text) if text.contains("checkpoint summary")));
        assert!(
            context
                .iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "recent prompt"))
        );
        assert!(
            !context
                .iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "old prompt"))
        );
        assert!(manager.context_tokens() > 0);
    }

    #[test]
    fn lists_sessions_and_finds_recent() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut first = SessionManager::new(&cwd, Some(&sessions), true);
        first.append_message(message("first session")).unwrap();
        let mut second = SessionManager::new(&cwd, Some(&sessions), true);
        second.append_message(message("second session")).unwrap();

        let sessions = list(&cwd, Some(&sessions), false, &providers::default_data_dir()).unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(
            sessions
                .iter()
                .any(|session| session.first_message == "first session")
        );
        assert!(most_recent(&cwd, None).is_ok());
    }

    #[test]
    fn context_entries_are_model_visible_but_not_display_items() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let mut session = SessionManager::new(&cwd, Some(&sessions), true);
        session.append_context("synthetic goal prompt").unwrap();
        session
            .append_message(ChatItem::User("visible prompt".into()))
            .unwrap();

        assert!(
            !session
                .chat_items()
                .iter()
                .any(|item| matches!(item, ChatItem::Context(_)))
        );
        assert!(session.chat_items_with_context().iter().any(
            |item| matches!(item, ChatItem::Context(text) if text == "synthetic goal prompt")
        ));
        assert!(session.context_items().iter().any(
            |item| matches!(item, ChatItem::Context(text) if text == "synthetic goal prompt")
        ));

        let path = session.file().unwrap().to_owned();
        let loaded = SessionManager::open(&path, Some(&sessions)).unwrap();
        assert!(
            !loaded
                .chat_items()
                .iter()
                .any(|item| matches!(item, ChatItem::Context(_)))
        );
        assert!(loaded.chat_items_with_context().iter().any(
            |item| matches!(item, ChatItem::Context(text) if text == "synthetic goal prompt")
        ));
    }

    #[test]
    fn compaction_prepares_a_safe_cut_and_only_dropped_messages() {
        let directory = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::in_memory(directory.path());
        manager
            .append_message(ChatItem::User("old prompt".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("old reply".into()))
            .unwrap();
        manager
            .append_message(ChatItem::User("recent prompt".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("recent reply".into()))
            .unwrap();

        let preparation = manager.prepare_compaction(5).unwrap();
        assert!(!preparation.is_split_turn);
        assert!(preparation.previous_summary.is_none());
        assert_eq!(preparation.messages_to_summarize.len(), 2);
        assert!(matches!(
            &preparation.messages_to_summarize[0],
            ChatItem::User(text) if text == "old prompt"
        ));
        assert!(matches!(
            &preparation.messages_to_summarize[1],
            ChatItem::Assistant(text) if text == "old reply"
        ));
        assert!(preparation.turn_prefix_messages.is_empty());

        manager
            .append_compaction(
                "checkpoint summary",
                &preparation.first_kept_entry_id,
                preparation.tokens_before,
                preparation.details.clone(),
                Some("system snapshot"),
            )
            .unwrap();
        let context = manager.context_items();
        assert!(
            matches!(&context[0], ChatItem::User(text) if text.contains("<summary>") && text.contains("checkpoint summary"))
        );
        assert!(manager.compaction_system_prompt().as_deref() == Some("system snapshot"));
        assert!(
            manager
                .context_items()
                .iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "recent prompt"))
        );
        assert!(
            !manager
                .context_items()
                .iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "old prompt"))
        );
    }

    #[test]
    fn usage_before_a_retained_user_message_does_not_split_the_previous_turn() {
        let mut manager = SessionManager::in_memory(Path::new("."));
        manager.append_message(message("old prompt")).unwrap();
        manager
            .append_message(ChatItem::Assistant("old reply".into()))
            .unwrap();
        manager.append_usage(SessionUsage::default()).unwrap();
        manager.append_message(message("recent prompt")).unwrap();
        let preparation = manager.prepare_compaction(1).unwrap();
        assert!(!preparation.is_split_turn);
        assert_eq!(preparation.messages_to_summarize.len(), 2);
        assert!(preparation.turn_prefix_messages.is_empty());
        assert_eq!(preparation.first_kept_entry_id, manager.entries[2].id);
    }

    #[test]
    fn compaction_prepares_a_turn_prefix_when_the_cut_splits_a_turn() {
        let directory = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::in_memory(directory.path());
        manager
            .append_message(ChatItem::User("old request".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("old answer".into()))
            .unwrap();
        manager
            .append_message(ChatItem::User("run the command".into()))
            .unwrap();
        manager
            .append_message(ChatItem::ToolCall {
                images: Vec::new(),
                id: "call".into(),
                name: "bash".into(),
                arguments: r#"{"command":"ls"}"#.into(),
                result: "file".into(),
                is_error: false,
                timing: crate::chat::Timing::new(0, 0),
            })
            .unwrap();

        let preparation = manager.prepare_compaction(1).unwrap();
        assert!(preparation.is_split_turn);
        assert!(matches!(
            &preparation.messages_to_summarize[0],
            ChatItem::User(text) if text == "old request"
        ));
        assert!(matches!(
            &preparation.turn_prefix_messages[0],
            ChatItem::User(text) if text == "run the command"
        ));
        assert!(matches!(
            &manager.projected_items(false, true)[0],
            ChatItem::User(_)
        ));
    }

    #[test]
    fn compaction_keeps_signed_tool_batches_intact_and_recognizes_context_turns() {
        let mut session = SessionManager::in_memory(Path::new("."));
        session.append_message(message("earlier request")).unwrap();
        session.append_context("continue the goal").unwrap();
        let thinking = ChatItem::Thinking(crate::chat::Thinking::with_replay(
            "",
            Some("signature".into()),
            "provider",
            "model",
        ));
        session.append_message(thinking.clone()).unwrap();
        session
            .append_message(ChatItem::Assistant(String::new()))
            .unwrap();
        for id in ["a", "b"] {
            session
                .append_message(ChatItem::ToolCall {
                    id: id.into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                    result: "output".into(),
                    images: Vec::new(),
                    is_error: false,
                    timing: crate::chat::Timing::new(0, 0),
                })
                .unwrap();
        }
        let prep = session.prepare_compaction(1).unwrap();
        assert_eq!(prep.messages_to_summarize, [message("earlier request")]);
        assert_eq!(
            prep.turn_prefix_messages,
            [ChatItem::Context("continue the goal".into())]
        );
        session
            .append_compaction(
                "summary",
                &prep.first_kept_entry_id,
                prep.tokens_before,
                prep.details,
                None,
            )
            .unwrap();
        let retained = session.context_items();
        assert_eq!(retained[1], thinking);
        assert!(
            matches!(&retained[2..], [ChatItem::Assistant(_), ChatItem::ToolCall { id: a, .. }, ChatItem::ToolCall { id: b, .. }] if a == "a" && b == "b")
        );
    }

    #[test]
    fn subsequent_compaction_reuses_the_previous_summary_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::in_memory(directory.path());
        for (user, assistant) in [
            ("one", "reply one"),
            ("two", "reply two"),
            ("three", "reply three"),
        ] {
            manager.append_message(ChatItem::User(user.into())).unwrap();
            manager
                .append_message(ChatItem::Assistant(assistant.into()))
                .unwrap();
        }
        let first = manager.prepare_compaction(5).unwrap();
        manager
            .append_compaction(
                "first summary",
                &first.first_kept_entry_id,
                first.tokens_before,
                first.details,
                None,
            )
            .unwrap();
        manager
            .append_message(ChatItem::User("four".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("reply four".into()))
            .unwrap();

        let second = manager.prepare_compaction(5).unwrap();
        assert_eq!(second.previous_summary.as_deref(), Some("first summary"));
        assert!(
            second
                .messages_to_summarize
                .iter()
                .chain(&second.turn_prefix_messages)
                .all(|item| !matches!(item, ChatItem::User(text) if text == "one"))
        );
        assert!(
            second
                .messages_to_summarize
                .iter()
                .chain(&second.turn_prefix_messages)
                .any(
                    |item| matches!(item, ChatItem::User(text) if text == "three" || text == "four")
                )
        );
    }

    #[test]
    fn stale_compaction_cannot_hide_a_different_branch() {
        let mut manager = SessionManager::in_memory(Path::new("."));
        manager.append_message(message("old branch")).unwrap();
        let old = manager.leaf_id.clone().unwrap();
        manager.reset_leaf();
        manager.append_message(message("new branch")).unwrap();
        assert!(
            manager
                .append_compaction("old summary", &old, 1, Default::default(), None)
                .is_err()
        );
        assert_eq!(manager.context_items(), [message("new branch")]);
    }

    #[test]
    fn compaction_prompt_snapshot_is_model_scoped() {
        let directory = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::in_memory(directory.path());
        manager
            .append_model_change("opencode-go", "deepseek-v4.1-flash")
            .unwrap();
        manager
            .append_message(ChatItem::User("prompt".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("reply".into()))
            .unwrap();
        let boundary = manager.leaf_id.clone().unwrap();
        manager
            .append_compaction(
                "summary",
                &boundary,
                10,
                crate::compaction::CompactionDetails::default(),
                Some("snapshot"),
            )
            .unwrap();
        assert_eq!(
            manager.compaction_system_prompt().as_deref(),
            Some("snapshot")
        );

        manager
            .append_model_change("openrouter", "other-model")
            .unwrap();
        assert!(manager.compaction_system_prompt().is_none());
    }

    #[test]
    fn small_contexts_report_nothing_to_compact() {
        let directory = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::in_memory(directory.path());
        manager
            .append_message(ChatItem::User("only prompt".into()))
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("only reply".into()))
            .unwrap();
        assert!(manager.prepare_compaction(20_000).is_none());
    }

    #[test]
    fn in_memory_sessions_never_write() {
        let directory = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::in_memory(directory.path());
        manager.append_message(message("hello")).unwrap();
        assert!(manager.file().is_none());
    }

    #[test]
    fn image_blocks_round_trip_in_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let sessions = directory.path().join("sessions");
        let image = crate::images::ImageBlock::new("image/png", "QUJD");
        let mut manager = SessionManager::new(&cwd, Some(&sessions), true);
        manager
            .append_message(ChatItem::UserWithImages {
                text: "what is this?".into(),
                images: vec![image.clone()],
            })
            .unwrap();
        manager
            .append_message(ChatItem::Assistant("an image".into()))
            .unwrap();
        manager
            .append_message(ChatItem::ToolCall {
                id: "call_1".into(),
                name: "mcp__screen__capture".into(),
                arguments: "{}".into(),
                result: "captured".into(),
                images: vec![image.clone()],
                is_error: false,
                timing: crate::chat::Timing::new(1, 1),
            })
            .unwrap();
        let path = manager.file().unwrap().to_owned();
        let loaded = SessionManager::open(&path, Some(&sessions)).unwrap();
        let items = loaded.chat_items();
        assert_eq!(
            items[0],
            ChatItem::UserWithImages {
                text: "what is this?".into(),
                images: vec![image.clone()],
            }
        );
        assert_eq!(items[2].images(), std::slice::from_ref(&image));
        let markdown = loaded.markdown();
        assert!(markdown.contains("![image 1: image/png]"));
        assert!(loaded.branch_points()[0].text.starts_with("what is this?"));
    }
}
