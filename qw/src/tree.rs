//! Session-tree flattening for the tree navigator.

use std::collections::HashSet;

use crate::chat::ChatItem;
use crate::session::{SessionEntry, SessionManager, SessionTreeNode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatTreeEntry {
    pub id: String,
    pub depth: usize,
    pub preview: String,
    pub has_children: bool,
    pub collapsed: bool,
    pub is_leaf: bool,
    pub italic: bool,
}

#[derive(Debug, Clone)]
pub struct TreeView {
    roots: Vec<SessionTreeNode>,
    collapsed: HashSet<String>,
    show_tools: bool,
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
            show_tools: true,
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
        };
        view.rebuild(leaf.as_deref());
        if view.entries.is_empty() {
            return None;
        }
        if let Some(index) = leaf
            .as_deref()
            .and_then(|leaf| view.entries.iter().position(|entry| entry.id == leaf))
        {
            view.selected = index;
        }
        Some(view)
    }

    fn rebuild(&mut self, leaf: Option<&str>) {
        let selected_id = self
            .entries
            .get(self.selected)
            .map(|entry| entry.id.clone());
        self.entries.clear();
        let roots = self.roots.clone();
        for root in &roots {
            self.push_visible(root, 0, leaf);
        }
        if let Some(id) = selected_id
            && let Some(index) = self.entries.iter().position(|entry| entry.id == id)
        {
            self.selected = index;
        }
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
    }

    fn push_visible(&mut self, node: &SessionTreeNode, depth: usize, leaf: Option<&str>) {
        // Metadata and hidden tools are not tree levels. Traverse through them
        // so later messages cannot disappear behind an omitted entry.
        if self.is_hidden(node) {
            for child in &node.children {
                self.push_visible(child, depth, leaf);
            }
            return;
        }
        let visible_children = node
            .children
            .iter()
            .filter(|child| !self.is_hidden(child))
            .count();
        let collapsed = self.collapsed.contains(&node.entry.id);
        self.entries.push(FlatTreeEntry {
            id: node.entry.id.clone(),
            depth,
            preview: preview(&node.entry),
            has_children: visible_children > 0,
            collapsed,
            is_leaf: Some(node.entry.id.as_str()) == leaf,
            italic: matches!(
                node.entry.message,
                Some(ChatItem::Assistant(_) | ChatItem::ToolCall { .. })
            ),
        });
        if !collapsed {
            // A parent-child conversation is one branch, not a staircase.
            // Only siblings created at a real fork add an indentation level.
            let child_depth = depth + usize::from(visible_children > 1);
            for child in &node.children {
                self.push_visible(child, child_depth, leaf);
            }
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

    fn is_hidden(&self, node: &SessionTreeNode) -> bool {
        node.entry.kind == "usage"
            || matches!(node.entry.message, Some(ChatItem::Thinking(_)))
            || (!self.show_tools && matches!(node.entry.message, Some(ChatItem::ToolCall { .. })))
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

fn preview(entry: &SessionEntry) -> String {
    let first_line = |text: &str| {
        text.lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    match &entry.message {
        Some(ChatItem::User(text) | ChatItem::Assistant(text) | ChatItem::Thinking(text)) => {
            first_line(text)
        }
        Some(ChatItem::System { name, body, .. }) => {
            format!("system {name}: {}", first_line(body))
        }
        Some(ChatItem::Error { source, body, .. }) => {
            format!("error {source}: {}", first_line(body))
        }
        Some(ChatItem::ToolCall {
            name, arguments, ..
        }) => format!("tool {name}: {}", first_line(arguments)),
        None => match entry.kind.as_str() {
            "compaction" => format!(
                "compaction: {}",
                first_line(entry.summary.as_deref().unwrap_or_default())
            ),
            "model_change" => format!(
                "model: {}/{}",
                entry.provider.as_deref().unwrap_or_default(),
                entry.model_id.as_deref().unwrap_or_default()
            ),
            "thinking_level_change" => format!(
                "thinking: {}",
                entry.thinking_level.as_deref().unwrap_or_default()
            ),
            "session_info" => format!("name: {}", entry.name.as_deref().unwrap_or_default()),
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
        assert!(view.entries[1..].iter().all(|entry| entry.depth == 1));
        assert_eq!(view.entries[1].preview, "root answer");
        assert_eq!(view.entries[2].preview, "continuation");
        assert_eq!(view.entries[4].preview, "fork");
    }

    #[test]
    fn thinking_is_hidden_and_other_roles_use_typography() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "plain question");
        session
            .append_message(ChatItem::Thinking("reasoning".into()))
            .unwrap();
        session
            .append_message(ChatItem::ToolCall {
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

        let view = TreeView::open(&session).unwrap();
        let styles = view
            .entries
            .iter()
            .map(|entry| (entry.preview.as_str(), entry.italic))
            .collect::<Vec<_>>();
        assert_eq!(
            styles,
            [
                ("plain question", false),
                ("tool bash: {}", true),
                ("plain answer", true),
                ("system checkpoint: saved", false),
            ]
        );
    }

    #[test]
    fn tools_can_be_hidden_without_losing_the_following_response() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = SessionManager::in_memory(directory.path());
        user(&mut session, "run a command");
        session
            .append_message(ChatItem::ToolCall {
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
        assert_eq!(view.entries.len(), 3);
        view.toggle_tools(&session);
        let rendered = view
            .entries
            .iter()
            .map(|entry| entry.preview.as_str())
            .collect::<Vec<_>>();
        assert_eq!(rendered, ["run a command", "command finished"]);
        assert!(view.entries.iter().all(|entry| entry.depth == 0));
        view.toggle_tools(&session);
        assert_eq!(view.entries.len(), 3);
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
