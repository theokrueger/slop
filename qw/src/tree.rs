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
}

#[derive(Debug, Clone)]
pub struct TreeView {
    roots: Vec<SessionTreeNode>,
    collapsed: HashSet<String>,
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
        if node.entry.kind == "usage" {
            return;
        }
        let visible_children = node
            .children
            .iter()
            .filter(|child| child.entry.kind != "usage")
            .count();
        let collapsed = self.collapsed.contains(&node.entry.id);
        self.entries.push(FlatTreeEntry {
            id: node.entry.id.clone(),
            depth,
            preview: preview(&node.entry),
            has_children: visible_children > 0,
            collapsed,
            is_leaf: Some(node.entry.id.as_str()) == leaf,
        });
        if !collapsed {
            for child in &node.children {
                self.push_visible(child, depth + 1, leaf);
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
        Some(ChatItem::User(text)) => format!("Q: {}", first_line(text)),
        Some(ChatItem::Assistant(text)) => format!("A: {}", first_line(text)),
        Some(ChatItem::Thinking(text)) => format!("thinking: {}", first_line(text)),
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
