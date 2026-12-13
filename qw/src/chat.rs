use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timing {
    pub current: Duration,
    pub total: Duration,
}

impl Timing {
    pub const fn new(current_ms: u64, total_ms: u64) -> Self {
        Self {
            current: Duration::from_millis(current_ms),
            total: Duration::from_millis(total_ms),
        }
    }
}

/// Presentation and persistence items shared by the harness and renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatItem {
    User(String),
    Assistant(String),
    Thinking(String),
    System {
        name: String,
        params: String,
        body: String,
        timing: Timing,
    },
    Error {
        source: String,
        body: String,
        timing: Timing,
    },
    ToolCall {
        #[serde(default)]
        id: String,
        name: String,
        arguments: String,
        result: String,
        #[serde(default)]
        is_error: bool,
        timing: Timing,
    },
}

/// Chat contents with an explicit revision for layout-cache invalidation.
#[derive(Debug, Default, Clone)]
pub struct ChatLog {
    items: Vec<ChatItem>,
    revision: u64,
    epoch: u64,
}

impl ChatLog {
    pub fn from_items(items: Vec<ChatItem>) -> Self {
        Self {
            items,
            revision: 1,
            epoch: 1,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn replace(&mut self, items: Vec<ChatItem>) {
        self.items = items;
        self.epoch = self.epoch.wrapping_add(1);
        self.bump();
    }

    pub fn push(&mut self, item: ChatItem) {
        self.items.push(item);
        self.bump();
    }

    pub fn replace_at(&mut self, index: usize, item: ChatItem) -> bool {
        if let Some(existing) = self.items.get_mut(index) {
            *existing = item;
            self.epoch = self.epoch.wrapping_add(1);
            self.bump();
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, index: usize) -> Option<ChatItem> {
        let item = (index < self.items.len()).then(|| self.items.remove(index));
        if item.is_some() {
            self.epoch = self.epoch.wrapping_add(1);
            self.bump();
        }
        item
    }

    pub fn extend(&mut self, items: impl IntoIterator<Item = ChatItem>) {
        let old_len = self.items.len();
        self.items.extend(items);
        if self.items.len() != old_len {
            self.bump();
        }
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
}

impl std::ops::Deref for ChatLog {
    type Target = [ChatItem];

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

/// Chat scrolling is stored as an offset from the bottom. Once content or
/// viewport metrics change, a non-bottom viewport keeps its absolute top row;
/// an offset of zero continues following new output.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChatScroll {
    offset: usize,
    max_offset: usize,
    viewport_height: usize,
    preserve_bottom_once: bool,
}

impl ChatScroll {
    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn top(&self) -> usize {
        self.max_offset - self.offset
    }

    pub fn viewport_height(&self) -> usize {
        self.viewport_height
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.offset = self.offset.saturating_add(lines).min(self.max_offset);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.offset = self.offset.saturating_sub(lines);
    }

    /// Keep the bottom visible item in place across a collapse/expand layout.
    pub fn preserve_bottom_on_next_layout(&mut self) {
        self.preserve_bottom_once = true;
    }

    pub fn scroll_to_bottom(&mut self) {
        self.offset = 0;
    }

    pub fn scroll_to(&mut self, row: usize) {
        self.offset = self.max_offset.saturating_sub(row.min(self.max_offset));
    }

    pub(crate) fn update_metrics(&mut self, content_height: usize, viewport_height: usize) {
        let preserve_bottom = std::mem::take(&mut self.preserve_bottom_once);
        let old_max = self.max_offset;
        let new_max = content_height.saturating_sub(viewport_height);
        self.max_offset = new_max;
        self.viewport_height = viewport_height;

        if self.offset > 0 && !preserve_bottom {
            if new_max >= old_max {
                self.offset = self.offset.saturating_add(new_max - old_max);
            } else {
                self.offset = self.offset.saturating_sub(old_max - new_max);
            }
        }
        self.offset = self.offset.min(self.max_offset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_keeps_epoch_but_replacement_changes_it() {
        let mut log = ChatLog::from_items(vec![ChatItem::Assistant("one".into())]);
        let epoch = log.epoch();
        log.push(ChatItem::Assistant("two".into()));
        assert_eq!(log.epoch(), epoch);
        log.replace(vec![ChatItem::Assistant("new".into())]);
        assert_ne!(log.epoch(), epoch);
    }

    #[test]
    fn scrolling_is_bounded_and_bottom_follows_output() {
        let mut scroll = ChatScroll::default();
        scroll.update_metrics(1_000, 100);
        assert_eq!(scroll.top(), 900);

        scroll.scroll_up(100);
        assert_eq!(scroll.offset(), 100);
        assert_eq!(scroll.top(), 800);
        scroll.update_metrics(1_100, 100);
        assert_eq!(scroll.top(), 800);

        scroll.scroll_down(200);
        scroll.update_metrics(1_200, 100);
        assert_eq!(scroll.offset(), 0);
        assert_eq!(scroll.top(), 1_100);
    }

    #[test]
    fn collapse_expand_can_preserve_the_bottom_anchor_once() {
        let mut scroll = ChatScroll::default();
        scroll.update_metrics(1_000, 100);
        scroll.scroll_up(100);
        scroll.preserve_bottom_on_next_layout();
        scroll.update_metrics(1_100, 100);

        assert_eq!(scroll.offset(), 100);
        assert_eq!(scroll.top(), 900);
        scroll.update_metrics(1_200, 100);
        assert_eq!(scroll.top(), 900);
    }

    #[test]
    fn scrolled_viewport_keeps_its_anchor_across_changes() {
        let mut scroll = ChatScroll::default();
        scroll.update_metrics(1_000, 100);
        scroll.scroll_up(100);
        assert_eq!(scroll.top(), 800);

        scroll.update_metrics(1_100, 100);
        assert_eq!(scroll.top(), 800);
        scroll.update_metrics(1_100, 50);
        assert_eq!(scroll.top(), 800);
        scroll.update_metrics(500, 100);
        assert_eq!(scroll.offset(), 0);
        assert_eq!(scroll.top(), 400);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChatPosition {
    pub row: usize,
    pub column: usize,
}

/// A visual chat selection. Positions are absolute rendered rows and terminal
/// cells, so scrolling does not change the selected content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatSelection {
    anchor: ChatPosition,
    focus: ChatPosition,
    selecting: bool,
}

impl ChatSelection {
    pub fn new(position: ChatPosition) -> Self {
        Self {
            anchor: position,
            focus: position,
            selecting: true,
        }
    }

    pub fn update_focus(&mut self, position: ChatPosition) {
        if self.selecting {
            self.focus = position;
        }
    }

    pub fn finish(&mut self) {
        self.selecting = false;
    }

    pub fn is_selecting(&self) -> bool {
        self.selecting
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }

    pub fn ordered(&self) -> (ChatPosition, ChatPosition) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}
