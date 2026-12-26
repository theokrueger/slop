//! Session-tree flattening for the tree navigator.

use std::collections::{HashMap, HashSet};

use crate::chat::ChatItem;
use crate::session::{SessionEntry, SessionManager};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeEntryKind {
    User,
    Assistant,
    Tool,
    Thinking,
    System,
    Error,
    Compaction,
    Model,
    ThinkingLevel,
    SessionInfo,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeGutter {
    /// Indentation level where the ancestor connector was drawn.
    pub position: usize,
    pub show: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatTreeEntry {
    pub id: String,
    /// Logical indentation level; each level is three cells wide.
    pub depth: usize,
    pub preview: String,
    pub kind: TreeEntryKind,
    pub has_children: bool,
    pub collapsed: bool,
    pub is_leaf: bool,
    pub italic: bool,
    pub show_connector: bool,
    pub is_last: bool,
    pub gutters: Vec<TreeGutter>,
    pub is_virtual_root_child: bool,
    pub on_active_path: bool,
}

#[derive(Debug, Clone)]
pub struct TreeView {
    collapsed: HashSet<String>,
    show_tools: bool,
    multiple_roots: bool,
    pub entries: Vec<FlatTreeEntry>,
    pub selected: usize,
    pub scroll: usize,
}

impl TreeView {
    pub fn open(session: &SessionManager) -> Option<Self> {
        let mut view = Self {
            collapsed: HashSet::new(),
            show_tools: false,
            multiple_roots: false,
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
        };
        view.rebuild(session);
        if view.entries.is_empty() {
            return None;
        }
        Some(view)
    }

    fn rebuild(&mut self, session: &SessionManager) {
        let selected = self.selected_id().map(str::to_owned);
        self.entries.clear();
        let branch = session.branch();
        let active = branch
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<HashSet<_>>();
        let leaf = branch
            .iter()
            .rev()
            .find(|entry| !is_hidden(entry, self.show_tools))
            .map(|entry| entry.id.as_str());
        let children = session.tree_children();
        let visible = |parent| visible_children(&children, parent, self.show_tools, &active);
        let roots = visible(None);
        self.multiple_roots = roots.len() > 1;

        // Iterative preorder keeps even thousands of linear tool rounds off
        // the call stack. Only forks add indentation or connector gutters.
        let mut pending = Vec::new();
        push_siblings(
            &mut pending,
            roots,
            usize::from(self.multiple_roots),
            &[],
            true,
        );
        while let Some(node) = pending.pop() {
            let entry = node.entry;
            let id = entry.id.as_str();
            let children = visible(Some(id));
            let collapsed = self.collapsed.contains(id);
            let kind = entry_kind(entry);
            self.entries.push(FlatTreeEntry {
                id: entry.id.clone(),
                depth: node.depth,
                preview: preview(entry),
                kind,
                has_children: !children.is_empty(),
                collapsed,
                is_leaf: Some(id) == leaf,
                italic: matches!(kind, TreeEntryKind::Assistant | TreeEntryKind::Tool),
                show_connector: node.branched,
                is_last: node.is_last,
                gutters: node.gutters.clone(),
                is_virtual_root_child: node.virtual_root_child,
                on_active_path: active.contains(id),
            });
            if collapsed || children.is_empty() {
                continue;
            }
            let depth = node.depth + usize::from(children.len() > 1 || node.branched);
            let mut gutters = node.gutters;
            if node.branched && !node.virtual_root_child {
                gutters.push(TreeGutter {
                    position: node
                        .depth
                        .saturating_sub(1 + usize::from(self.multiple_roots)),
                    show: !node.is_last,
                });
            }
            push_siblings(&mut pending, children, depth, &gutters, false);
        }

        // Filtering can hide the selection. Fall back to its closest visible
        // ancestor, or to the active leaf when opening the view.
        let indices = self
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id.as_str(), index))
            .collect::<HashMap<_, _>>();
        self.selected = selected
            .as_deref()
            .and_then(|id| {
                indices.get(id).copied().or_else(|| {
                    session
                        .path_to(id)
                        .iter()
                        .rev()
                        .find_map(|entry| indices.get(entry.id.as_str()).copied())
                })
            })
            .or_else(|| leaf.and_then(|id| indices.get(id).copied()))
            .unwrap_or(0);
    }

    pub fn move_selection(&mut self, forward: bool) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = if forward {
            (self.selected + 1) % self.entries.len()
        } else {
            self.selected
                .checked_sub(1)
                .unwrap_or(self.entries.len() - 1)
        };
    }

    pub fn show_tools(&self) -> bool {
        self.show_tools
    }

    pub fn multiple_roots(&self) -> bool {
        self.multiple_roots
    }

    pub fn toggle_tools(&mut self, session: &SessionManager) {
        self.show_tools = !self.show_tools;
        self.rebuild(session);
    }

    pub fn toggle_selected(&mut self, session: &SessionManager) {
        let Some(entry) = self.entries.get(self.selected) else {
            return;
        };
        if !entry.has_children {
            return;
        }
        let id = entry.id.clone();
        if !self.collapsed.remove(&id) {
            self.collapsed.insert(id);
        }
        self.rebuild(session);
    }

    pub fn selected_id(&self) -> Option<&str> {
        self.entries
            .get(self.selected)
            .map(|entry| entry.id.as_str())
    }

    pub fn select(&mut self, index: usize) {
        self.selected = index.min(self.entries.len().saturating_sub(1));
    }
}

struct PendingNode<'a> {
    entry: &'a SessionEntry,
    depth: usize,
    branched: bool,
    is_last: bool,
    virtual_root_child: bool,
    gutters: Vec<TreeGutter>,
}

fn push_siblings<'a>(
    pending: &mut Vec<PendingNode<'a>>,
    siblings: Vec<&'a SessionEntry>,
    depth: usize,
    gutters: &[TreeGutter],
    roots: bool,
) {
    let count = siblings.len();
    for (index, entry) in siblings.into_iter().enumerate().rev() {
        pending.push(PendingNode {
            entry,
            depth,
            branched: count > 1,
            is_last: index + 1 == count,
            virtual_root_child: roots && count > 1,
            gutters: gutters.to_vec(),
        });
    }
}

/// Promote descendants of hidden nodes in transcript order, then put the
/// active branch first without reordering the remaining siblings.
fn visible_children<'a>(
    children: &HashMap<Option<&'a str>, Vec<&'a SessionEntry>>,
    parent: Option<&'a str>,
    show_tools: bool,
    active: &HashSet<&str>,
) -> Vec<&'a SessionEntry> {
    let mut pending = Vec::new();
    let mut visible = Vec::new();
    if let Some(entries) = children.get(&parent) {
        pending.extend(entries.iter().rev().copied());
    }
    while let Some(entry) = pending.pop() {
        if is_hidden(entry, show_tools) {
            if let Some(entries) = children.get(&Some(entry.id.as_str())) {
                pending.extend(entries.iter().rev().copied());
            }
        } else {
            visible.push(entry);
        }
    }
    visible.sort_by_key(|entry| !active.contains(entry.id.as_str()));
    visible
}

fn is_hidden(entry: &SessionEntry, show_tools: bool) -> bool {
    matches!(
        entry.kind.as_str(),
        "usage"
            | "context"
            | "model_change"
            | "thinking_level_change"
            | "session_info"
            | "agent_tree"
    ) || matches!(
        entry.message,
        Some(ChatItem::Thinking(_) | ChatItem::Context(_))
    ) || entry.message.as_ref().is_some_and(ChatItem::is_replay_only)
        || (!show_tools
            && matches!(
                entry.message,
                Some(ChatItem::ToolCall { .. } | ChatItem::ToolCallStream { .. })
            ))
}

fn entry_kind(entry: &SessionEntry) -> TreeEntryKind {
    match &entry.message {
        Some(ChatItem::User(_) | ChatItem::UserWithImages { .. }) => TreeEntryKind::User,
        Some(ChatItem::Context(_) | ChatItem::Command(_)) => TreeEntryKind::Other,
        Some(ChatItem::Assistant(_)) => TreeEntryKind::Assistant,
        Some(ChatItem::ToolCall { .. } | ChatItem::ToolCallStream { .. }) => TreeEntryKind::Tool,
        Some(ChatItem::Thinking(_)) => TreeEntryKind::Thinking,
        Some(ChatItem::System { .. }) => TreeEntryKind::System,
        Some(ChatItem::Error { .. }) => TreeEntryKind::Error,
        None => match entry.kind.as_str() {
            "compaction" => TreeEntryKind::Compaction,
            "model_change" => TreeEntryKind::Model,
            "thinking_level_change" => TreeEntryKind::ThinkingLevel,
            "session_info" => TreeEntryKind::SessionInfo,
            _ => TreeEntryKind::Other,
        },
    }
}

fn preview(entry: &SessionEntry) -> String {
    let first_line = |text: &str| {
        text.lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    match &entry.message {
        Some(
            ChatItem::User(text)
            | ChatItem::UserWithImages { text, .. }
            | ChatItem::Assistant(text)
            | ChatItem::Context(text)
            | ChatItem::Command(text),
        ) => first_line(text),
        Some(ChatItem::Thinking(thinking)) => first_line(&thinking.text),
        Some(ChatItem::System { body, .. }) | Some(ChatItem::Error { body, .. }) => {
            first_line(body)
        }
        Some(ChatItem::ToolCall {
            name, arguments, ..
        })
        | Some(ChatItem::ToolCallStream {
            name, arguments, ..
        }) => {
            let value = serde_json::from_str::<serde_json::Value>(arguments).ok();
            let text = if name == "bash" {
                value
                    .as_ref()
                    .and_then(|value| value["command"].as_str())
                    .map(first_line)
                    .unwrap_or_else(|| first_line(arguments))
            } else {
                first_line(arguments)
            };
            format!("{name}: {text}")
        }
        None => match entry.kind.as_str() {
            "compaction" => format!(
                "{}k tokens",
                entry.tokens_before.unwrap_or_default().div_ceil(1_000)
            ),
            "model_change" => entry.model_id.clone().unwrap_or_default(),
            "thinking_level_change" => entry.thinking_level.clone().unwrap_or_default(),
            "session_info" => entry
                .name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "empty".into()),
            kind => kind.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionUsage;

    fn user(session: &mut SessionManager, text: &str) {
        session.append_message(ChatItem::User(text.into())).unwrap();
    }

    fn assistant(session: &mut SessionManager, text: &str) {
        session
            .append_message(ChatItem::Assistant(text.into()))
            .unwrap();
    }

    #[test]
    fn long_linear_histories_and_hidden_chains_do_not_require_recursion() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        for _ in 0..2000 {
            user(&mut session, "prompt");
        }
        for _ in 0..2000 {
            session.append_context("hidden").unwrap();
        }
        let view = TreeView::open(&session).unwrap();
        assert_eq!(view.entries.len(), 2000);
        assert_eq!(view.selected, 1999);
        assert!(view.entries[view.selected].is_leaf);
    }

    #[test]
    fn linear_messages_align_and_only_forks_indent() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "root");
        assistant(&mut session, "root answer");
        user(&mut session, "continuation");
        assistant(&mut session, "continuation answer");

        let view = TreeView::open(&session).unwrap();
        assert!(view.entries.iter().all(|entry| entry.depth == 0));

        let root = session.tree().remove(0).entry.id;
        session.branch_at(&root).unwrap();
        user(&mut session, "fork");
        assistant(&mut session, "fork answer");

        let view = TreeView::open(&session).unwrap();
        assert_eq!(view.entries.len(), 6);
        assert_eq!(view.entries[0].preview, "root");
        assert_eq!(view.entries[0].depth, 0);
        assert_eq!(view.entries[1].preview, "fork");
        assert_eq!(view.entries[1].depth, 1);
        assert_eq!(view.entries[2].preview, "fork answer");
        assert_eq!(view.entries[2].depth, 2);
        assert_eq!(view.entries[3].preview, "root answer");
        assert_eq!(view.entries[3].depth, 1);
        assert_eq!(view.entries[4].preview, "continuation");
        assert_eq!(view.entries[4].depth, 2);
        assert_eq!(view.entries[5].preview, "continuation answer");
        assert_eq!(view.entries[5].depth, 2);
        assert!(!view.multiple_roots());
    }

    #[test]
    fn roots_and_branches_get_qw_style_connectors() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "root");
        assistant(&mut session, "root answer");
        let root = session.tree().remove(0).entry.id;
        session.branch_at(&root).unwrap();
        user(&mut session, "fork");
        assistant(&mut session, "fork answer");

        let view = TreeView::open(&session).unwrap();
        assert!(view.entries[1].show_connector);
        assert!(!view.entries[1].is_last);
        assert_eq!(view.entries[1].gutters.len(), 0);
        assert!(view.entries[2].on_active_path);
        assert_eq!(
            view.entries[2].gutters,
            [TreeGutter {
                position: 0,
                show: true
            }]
        );
        assert!(view.entries[3].show_connector);
        assert!(view.entries[3].is_last);
    }

    #[test]
    fn multiple_roots_are_grouped_under_a_virtual_root() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "root one");
        session.reset_leaf();
        user(&mut session, "root two");

        let view = TreeView::open(&session).unwrap();
        assert!(view.multiple_roots());
        assert_eq!(view.entries[0].depth, 1);
        assert_eq!(view.entries[1].depth, 1);
        assert!(
            view.entries
                .iter()
                .all(|entry| !entry.show_connector || entry.is_virtual_root_child)
        );
        assert!(view.entries[0].on_active_path);
    }

    #[test]
    fn thinking_is_hidden_and_other_roles_use_typography() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "plain question");
        session
            .append_message(ChatItem::Thinking(crate::chat::Thinking::new("reasoning")))
            .unwrap();
        session
            .append_message(ChatItem::ToolCall {
                images: Vec::new(),
                id: "call".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                result: "ok".into(),
                is_error: false,
                timing: crate::chat::Timing::new(0, 0),
            })
            .unwrap();
        assistant(&mut session, "plain answer");
        session
            .append_message(ChatItem::System {
                name: "checkpoint".into(),
                params: String::new(),
                body: "saved".into(),
                timing: crate::chat::Timing::new(0, 0),
            })
            .unwrap();

        let mut view = TreeView::open(&session).unwrap();
        view.toggle_tools(&session);
        let styles = view
            .entries
            .iter()
            .map(|entry| (entry.preview.as_str(), entry.italic))
            .collect::<Vec<_>>();
        assert_eq!(
            styles,
            [
                ("plain question", false),
                ("bash: {}", true),
                ("plain answer", true),
                ("saved", false),
            ]
        );
    }

    #[test]
    fn tools_are_hidden_by_default_without_losing_the_following_response() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "run a command");
        session
            .append_message(ChatItem::ToolCall {
                images: Vec::new(),
                id: "call".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                result: "ok".into(),
                is_error: false,
                timing: crate::chat::Timing::new(0, 0),
            })
            .unwrap();
        assistant(&mut session, "command finished");

        let mut view = TreeView::open(&session).unwrap();
        assert_eq!(view.entries.len(), 2);
        let rendered = view
            .entries
            .iter()
            .map(|entry| entry.preview.as_str())
            .collect::<Vec<_>>();
        assert_eq!(rendered, ["run a command", "command finished"]);
        assert!(view.entries.iter().all(|entry| entry.depth == 0));
        view.toggle_tools(&session);
        assert_eq!(view.entries.len(), 3);
        view.toggle_tools(&session);
        assert_eq!(view.entries.len(), 2);
    }

    #[test]
    fn hidden_branch_promotes_children_in_active_then_session_order() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "root");
        let root = session.effective_leaf_id().unwrap();
        assistant(&mut session, "earlier sibling");
        session.branch_at(&root).unwrap();
        session.append_context("hidden parent").unwrap();
        let hidden_parent = session.effective_leaf_id().unwrap();
        assistant(&mut session, "inactive child");
        session.branch_at(&hidden_parent).unwrap();
        assistant(&mut session, "active child");

        let view = TreeView::open(&session).unwrap();
        let rendered = view
            .entries
            .iter()
            .map(|entry| (entry.preview.as_str(), entry.depth))
            .collect::<Vec<_>>();
        assert_eq!(
            rendered,
            [
                ("root", 0),
                ("active child", 1),
                ("earlier sibling", 1),
                ("inactive child", 1),
            ]
        );
        assert_eq!(view.selected_id(), session.effective_leaf_id().as_deref());
    }

    #[test]
    fn hidden_usage_does_not_hide_later_messages() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "before usage");
        session
            .append_usage(SessionUsage {
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                context_tokens: 2,
                context_estimated: false,
                context_prompt_tokens: 1,
                context_cache_read_tokens: 0,
                context_cache_write_tokens: 0,
                cost_usd: 0.0,
                missed_tokens: 0,
                missed_cost: 0.0,
            })
            .unwrap();
        user(&mut session, "after usage");

        let view = TreeView::open(&session).unwrap();
        let rendered = view
            .entries
            .iter()
            .map(|entry| entry.preview.as_str())
            .collect::<Vec<_>>();
        assert_eq!(rendered, ["before usage", "after usage"]);
        assert!(view.entries.iter().all(|entry| entry.depth == 0));
    }
}
