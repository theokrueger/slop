//! Session-tree flattening for the tree navigator.

use std::collections::{HashMap, HashSet};

use crate::chat::ChatItem;
use crate::session::{SessionEntry, SessionManager, SessionTreeNode};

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
    roots: Vec<SessionTreeNode>,
    collapsed: HashSet<String>,
    show_tools: bool,
    multiple_roots: bool,
    pub entries: Vec<FlatTreeEntry>,
    pub selected: usize,
    pub scroll: usize,
}

impl TreeView {
    pub fn open(session: &SessionManager) -> Option<Self> {
        let roots = session.tree();
        let leaf = session.effective_leaf_id();
        let mut view = Self {
            roots,
            collapsed: HashSet::new(),
            show_tools: false,
            multiple_roots: false,
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
        };
        view.rebuild(leaf.as_deref());
        if view.entries.is_empty() {
            return None;
        }
        view.select_nearest(leaf.as_deref());
        Some(view)
    }

    fn rebuild(&mut self, leaf: Option<&str>) {
        let selected_id = self
            .entries
            .get(self.selected)
            .map(|entry| entry.id.clone());
        self.entries.clear();
        let active_path = active_path_ids(&self.roots, leaf);
        let mut containing_active = HashSet::new();
        for root in &self.roots {
            mark_containing_active(root, &active_path, &mut containing_active);
        }
        let roots = visible_nodes(&self.roots, self.show_tools);
        let multiple_roots = roots.len() > 1;
        let mut flattener = TreeFlattener {
            entries: &mut self.entries,
            collapsed: &self.collapsed,
            show_tools: self.show_tools,
            active_path: &active_path,
            containing_active: &containing_active,
            multiple_roots,
            leaf,
        };
        let ordered_roots = order_siblings(&roots, &containing_active);
        let last = ordered_roots.len().saturating_sub(1);
        for (index, root) in ordered_roots.into_iter().enumerate() {
            flattener.push_visible(
                root,
                usize::from(multiple_roots),
                multiple_roots,
                multiple_roots,
                index == last,
                Vec::new(),
                multiple_roots,
            );
        }
        self.multiple_roots = multiple_roots;
        if let Some(id) = selected_id {
            self.select_nearest(Some(&id));
        }
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
    }

    /// Select the entry, or its nearest visible ancestor when filtering hid it.
    fn select_nearest(&mut self, id: Option<&str>) {
        let Some(id) = id else {
            return;
        };
        if let Some(index) = self.entries.iter().position(|entry| entry.id == id) {
            self.selected = index;
            return;
        }
        let mut parents = HashMap::new();
        collect_parents(&self.roots, &mut parents);
        let mut current = parents.get(id).cloned().flatten();
        while let Some(parent) = current {
            if let Some(index) = self.entries.iter().position(|entry| entry.id == parent) {
                self.selected = index;
                return;
            }
            current = parents.get(&parent).cloned().flatten();
        }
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
        self.rebuild(session.effective_leaf_id().as_deref());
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
        self.rebuild(session.effective_leaf_id().as_deref());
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

struct TreeFlattener<'a> {
    entries: &'a mut Vec<FlatTreeEntry>,
    collapsed: &'a HashSet<String>,
    show_tools: bool,
    active_path: &'a HashSet<String>,
    containing_active: &'a HashSet<String>,
    multiple_roots: bool,
    leaf: Option<&'a str>,
}

impl TreeFlattener<'_> {
    #[allow(clippy::too_many_arguments)]
    fn push_visible(
        &mut self,
        node: &SessionTreeNode,
        depth: usize,
        just_branched: bool,
        show_connector: bool,
        is_last: bool,
        gutters: Vec<TreeGutter>,
        is_virtual_root_child: bool,
    ) {
        let children = visible_nodes(&node.children, self.show_tools);
        let has_children = !children.is_empty();
        let collapsed = self.collapsed.contains(&node.entry.id);
        let kind = entry_kind(&node.entry);
        self.entries.push(FlatTreeEntry {
            id: node.entry.id.clone(),
            depth,
            preview: preview(&node.entry),
            kind,
            has_children,
            collapsed,
            is_leaf: Some(node.entry.id.as_str()) == self.leaf,
            italic: matches!(kind, TreeEntryKind::Assistant | TreeEntryKind::Tool),
            show_connector,
            is_last,
            gutters: gutters.clone(),
            is_virtual_root_child,
            on_active_path: self.active_path.contains(&node.entry.id),
        });
        if collapsed {
            return;
        }

        let children = order_siblings(&children, self.containing_active);
        let multiple_children = children.len() > 1;
        let child_depth = if multiple_children || (just_branched && depth > 0) {
            depth + 1
        } else {
            depth
        };
        let connector_displayed = show_connector && !is_virtual_root_child;
        let display_depth = if self.multiple_roots {
            depth.saturating_sub(1)
        } else {
            depth
        };
        let connector_position = display_depth.saturating_sub(1);
        let child_gutters = if connector_displayed {
            let mut child_gutters = gutters;
            child_gutters.push(TreeGutter {
                position: connector_position,
                show: !is_last,
            });
            child_gutters
        } else {
            gutters
        };
        let last = children.len().saturating_sub(1);
        for (index, child) in children.into_iter().enumerate() {
            self.push_visible(
                child,
                child_depth,
                multiple_children,
                multiple_children,
                index == last,
                child_gutters.clone(),
                false,
            );
        }
    }
}

fn visible_nodes(nodes: &[SessionTreeNode], show_tools: bool) -> Vec<&SessionTreeNode> {
    fn collect<'a>(
        nodes: &'a [SessionTreeNode],
        show_tools: bool,
        visible: &mut Vec<&'a SessionTreeNode>,
    ) {
        for node in nodes {
            if is_hidden(node, show_tools) {
                collect(&node.children, show_tools, visible);
            } else {
                visible.push(node);
            }
        }
    }

    let mut visible = Vec::new();
    collect(nodes, show_tools, &mut visible);
    visible
}

fn is_hidden(node: &SessionTreeNode, show_tools: bool) -> bool {
    node.entry.kind == "usage"
        || node.entry.kind == "context"
        || matches!(node.entry.message, Some(ChatItem::Thinking(_)))
        || node
            .entry
            .message
            .as_ref()
            .is_some_and(ChatItem::is_tool_round_boundary)
        || matches!(
            node.entry.kind.as_str(),
            "model_change" | "thinking_level_change" | "session_info" | "agent_tree"
        )
        || (!show_tools && matches!(node.entry.message, Some(ChatItem::ToolCall { .. })))
}

fn order_siblings<'a>(
    nodes: &[&'a SessionTreeNode],
    containing_active: &HashSet<String>,
) -> Vec<&'a SessionTreeNode> {
    let mut ordered = Vec::with_capacity(nodes.len());
    for &node in nodes {
        if containing_active.contains(&node.entry.id) {
            ordered.push(node);
        }
    }
    for &node in nodes {
        if !containing_active.contains(&node.entry.id) {
            ordered.push(node);
        }
    }
    ordered
}

fn active_path_ids(roots: &[SessionTreeNode], leaf: Option<&str>) -> HashSet<String> {
    let Some(leaf) = leaf else {
        return HashSet::new();
    };
    let mut parents = HashMap::new();
    collect_parents(roots, &mut parents);
    let mut active = HashSet::new();
    let mut current = Some(leaf.to_owned());
    while let Some(id) = current {
        active.insert(id.clone());
        current = parents.get(&id).cloned().flatten();
    }
    active
}

fn collect_parents(nodes: &[SessionTreeNode], parents: &mut HashMap<String, Option<String>>) {
    for node in nodes {
        parents.insert(node.entry.id.clone(), node.entry.parent_id.clone());
        collect_parents(&node.children, parents);
    }
}

fn mark_containing_active(
    node: &SessionTreeNode,
    active_path: &HashSet<String>,
    containing: &mut HashSet<String>,
) -> bool {
    let mut has = active_path.contains(&node.entry.id);
    for child in &node.children {
        has |= mark_containing_active(child, active_path, containing);
    }
    if has {
        containing.insert(node.entry.id.clone());
    }
    has
}

fn entry_kind(entry: &SessionEntry) -> TreeEntryKind {
    match &entry.message {
        Some(ChatItem::User(_) | ChatItem::UserWithImages { .. }) => TreeEntryKind::User,
        Some(ChatItem::Context(_)) => TreeEntryKind::Other,
        Some(ChatItem::Assistant(_)) => TreeEntryKind::Assistant,
        Some(ChatItem::ToolCall { .. }) => TreeEntryKind::Tool,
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
            | ChatItem::Context(text),
        ) => first_line(text),
        Some(ChatItem::Thinking(thinking)) => first_line(&thinking.text),
        Some(ChatItem::System { body, .. }) | Some(ChatItem::Error { body, .. }) => {
            first_line(body)
        }
        Some(ChatItem::ToolCall {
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
