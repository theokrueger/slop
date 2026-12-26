use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::images::ImageBlock;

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

/// A reasoning block and the provider-specific replay metadata needed to send
/// it back with later requests. `signature` is opaque to qw and mirrors the
/// `thinkingSignature` concept; `provider`/`model` identify the model that
/// produced it so reasoning is not replayed to a different model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thinking {
    pub text: String,
    pub signature: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
}

impl Thinking {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            signature: None,
            provider: None,
            model: None,
        }
    }

    pub fn with_replay(
        text: impl Into<String>,
        signature: Option<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            text: text.into(),
            signature,
            provider: Some(provider.into()),
            model: Some(model.into()),
        }
    }

    /// Reasoning is only replayed to the model that produced it. Entries from
    /// older sessions have no attribution and are treated as compatible.
    pub fn is_from(&self, provider: &str, model: &str) -> bool {
        self.provider
            .as_deref()
            .is_none_or(|value| value == provider)
            && self.model.as_deref().is_none_or(|value| value == model)
    }
}

impl Serialize for Thinking {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if self.signature.is_none() && self.provider.is_none() && self.model.is_none() {
            return serializer.serialize_str(&self.text);
        }
        #[derive(Serialize)]
        struct Block<'a> {
            text: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            signature: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            provider: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            model: &'a Option<String>,
        }
        Block {
            text: &self.text,
            signature: &self.signature,
            provider: &self.provider,
            model: &self.model,
        }
        .serialize(serializer)
    }
}

impl From<String> for Thinking {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

impl From<&str> for Thinking {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl<'de> Deserialize<'de> for Thinking {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Legacy(String),
            Block {
                text: String,
                #[serde(default)]
                signature: Option<String>,
                #[serde(default)]
                provider: Option<String>,
                #[serde(default)]
                model: Option<String>,
            },
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Legacy(text) => Self::new(text),
            Repr::Block {
                text,
                signature,
                provider,
                model,
            } => Self {
                text,
                signature,
                provider,
                model,
            },
        })
    }
}

/// Presentation and persistence items shared by the harness and renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatItem {
    User(String),
    /// A user message with attached image blocks.
    UserWithImages {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageBlock>,
    },
    /// Model-visible context that was not typed by the user (for example a
    /// goal continuation prompt). It is sent to the model as a user message but
    /// is hidden from the chat and prompt history.
    Context(String),
    /// A slash command invocation remembered in the prompt history. It has no
    /// display text and is never sent to the model, so only the editor's
    /// Up/Down cycling sees it.
    Command(String),
    Assistant(String),
    Thinking(Thinking),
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
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageBlock>,
        #[serde(default)]
        is_error: bool,
        timing: Timing,
    },
    /// A tool call whose arguments are still streaming from the provider.
    /// Transient: never persisted to the session or sent back to the model.
    ToolCallStream {
        /// Provider-assigned position of the call within this response.
        index: usize,
        id: String,
        name: String,
        arguments: String,
    },
}

impl ChatItem {
    pub(crate) fn user_with_images(text: String, images: Vec<ImageBlock>) -> Self {
        if images.is_empty() {
            Self::User(text)
        } else {
            Self::UserWithImages { text, images }
        }
    }

    pub fn user_text(&self) -> Option<&str> {
        match self {
            Self::User(text) | Self::UserWithImages { text, .. } => Some(text),
            _ => None,
        }
    }

    /// Tool calls and asides have expandable details.
    pub(crate) fn is_collapsible(&self) -> bool {
        matches!(self, Self::ToolCall { .. } | Self::ToolCallStream { .. })
            || matches!(self, Self::System { name, .. } if name == "aside")
    }

    /// Subagent deliveries and background process completions are tool output
    /// rendered in the chat, but they are not part of the model conversation.
    pub(crate) fn is_tool_notice(&self) -> bool {
        matches!(
            self,
            Self::ToolCall { id, name, .. }
                if id.is_empty() && matches!(name.as_str(), "agent" | "bash_background")
        )
    }

    /// Tool round boundaries, opaque provider metadata, and remembered
    /// commands have no display text.
    pub(crate) fn is_replay_only(&self) -> bool {
        matches!(self, Self::Assistant(text) if text.is_empty())
            || matches!(self, Self::Command(_))
            || matches!(self, Self::Thinking(block) if block.text.trim().is_empty() && block.signature.is_some())
    }

    pub fn images(&self) -> &[ImageBlock] {
        match self {
            Self::UserWithImages { images, .. } | Self::ToolCall { images, .. } => images,
            _ => &[],
        }
    }
}

/// Chat contents with an explicit revision for layout-cache invalidation.
#[derive(Debug, Default, Clone)]
pub struct ChatLog {
    items: Vec<ChatItem>,
    revision: u64,
    epoch: u64,
    dirty_from: Option<usize>,
}

impl ChatLog {
    pub fn from_items(items: Vec<ChatItem>) -> Self {
        Self {
            items,
            revision: 1,
            epoch: 1,
            dirty_from: Some(0),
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
        self.invalidate_from(0);
    }

    pub fn push(&mut self, item: ChatItem) {
        self.items.push(item);
        self.bump();
    }

    pub fn insert(&mut self, index: usize, item: ChatItem) {
        let index = index.min(self.items.len());
        self.items.insert(index, item);
        self.invalidate_from(index);
    }

    pub fn replace_at(&mut self, index: usize, item: ChatItem) -> bool {
        self.update_at(index, |existing| *existing = item)
    }

    pub(crate) fn update_at(&mut self, index: usize, update: impl FnOnce(&mut ChatItem)) -> bool {
        let Some(item) = self.items.get_mut(index) else {
            return false;
        };
        update(item);
        self.invalidate_from(index);
        true
    }

    pub fn remove(&mut self, index: usize) -> Option<ChatItem> {
        if index >= self.items.len() {
            return None;
        }
        let item = self.items.remove(index);
        self.invalidate_from(index);
        Some(item)
    }

    /// Lowest modified item index since the renderer last updated its cache.
    /// Pure appends already appear after the cached prefix.
    pub(crate) fn take_dirty_from(&mut self) -> Option<usize> {
        self.dirty_from.take()
    }

    pub fn extend(&mut self, items: impl IntoIterator<Item = ChatItem>) {
        let old_len = self.items.len();
        self.items.extend(items);
        if self.items.len() != old_len {
            self.bump();
        }
    }

    fn invalidate_from(&mut self, index: usize) {
        self.dirty_from = Some(self.dirty_from.map_or(index, |old| old.min(index)));
        self.epoch = self.epoch.wrapping_add(1);
        self.bump();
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
    fn thinking_replay_respects_each_known_origin_field() {
        for (field, value) in [("provider", "original"), ("model", "model-a")] {
            let block: Thinking = serde_json::from_value(serde_json::json!({
                "text": "plan", (field): value
            }))
            .unwrap();
            assert!(block.is_from("original", "model-a"));
            assert!(!block.is_from("other", "model-b"));
        }
        assert!(Thinking::new("legacy").is_from("other", "model-b"));
    }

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
