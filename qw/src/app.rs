use std::collections::VecDeque;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::chat::{ChatItem, ChatLog, ChatPosition, ChatScroll, ChatSelection};
use crate::commands::{self, SlashCommand};
use crate::editor::Editor;
use crate::harness::{self, DummyHarness, Harness, Status};

const MOUSE_SCROLL_LINES: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    OpenExternalEditor,
    CopySelection,
}

#[derive(Debug)]
pub struct App {
    pub chat: ChatLog,
    pub editor: Editor,
    pub status: Status,
    pub show_thinking: bool,
    pub show_tool_content: bool,
    pub(crate) chat_scroll: ChatScroll,
    pub(crate) chat_layout: crate::ui::ChatLayout,
    pub(crate) chat_area: Rect,
    pub(crate) chat_visible_start: usize,
    pub(crate) user_prompt_rows: Vec<usize>,
    pub(crate) chat_selection: Option<ChatSelection>,
    pub(crate) selected_text: Option<String>,
    harness: Box<dyn Harness>,
    pending_actions: VecDeque<AppAction>,
    command_filter: String,
    command_index: usize,
    pub(crate) tree_selection: Option<usize>,
    pub(crate) tree_scroll: usize,
    should_quit: bool,
}

impl App {
    pub fn new(directory: String) -> Self {
        Self::with_harness(directory, Box::<DummyHarness>::default())
    }

    pub fn with_harness(directory: String, harness: Box<dyn Harness>) -> Self {
        Self {
            chat: ChatLog::from_items(harness::dummy_conversation()),
            editor: Editor::default(),
            status: harness::dummy_status(directory),
            show_thinking: false,
            show_tool_content: false,
            chat_scroll: ChatScroll::default(),
            chat_layout: crate::ui::ChatLayout::default(),
            chat_area: Rect::ZERO,
            chat_visible_start: 0,
            user_prompt_rows: Vec::new(),
            chat_selection: None,
            selected_text: None,
            harness,
            pending_actions: VecDeque::new(),
            command_filter: String::new(),
            command_index: 0,
            tree_selection: None,
            tree_scroll: 0,
            should_quit: false,
        }
    }

    pub fn set_chat(&mut self, items: Vec<ChatItem>) {
        self.chat.replace(items);
    }

    pub fn extend_chat(&mut self, items: impl IntoIterator<Item = ChatItem>) {
        self.chat.extend(items);
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Add a runtime-produced item. ChatScroll preserves the current anchor
    /// when scrolled and continues following output when at the bottom.
    pub fn push_chat_item(&mut self, item: ChatItem) {
        self.chat.push(item);
    }

    pub fn show_error(&mut self, message: impl Into<String>) {
        self.chat.push(ChatItem::Error {
            source: "external editor".into(),
            body: message.into(),
            timing: crate::chat::Timing::new(0, 0),
        });
        self.chat_scroll.scroll_to_bottom();
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.selected_text.as_deref()
    }

    pub fn take_action(&mut self) -> Option<AppAction> {
        self.pending_actions.pop_front()
    }

    pub fn command_candidates(&self) -> Vec<&'static SlashCommand> {
        commands::candidates(self.editor.text())
    }

    pub fn tree_entries(&self) -> Vec<crate::tree::TreeEntry> {
        crate::tree::entries(&self.chat, &self.user_prompt_rows)
    }

    pub fn selected_tree_entry(&self) -> Option<usize> {
        self.tree_selection
    }

    pub fn selected_command(&self) -> usize {
        self.command_index
    }

    pub(crate) fn sync_command_state(&mut self) {
        if self.command_filter != self.editor.text() {
            self.command_filter = self.editor.text().to_owned();
            self.command_index = 0;
        }
        let count = self.command_candidates().len();
        self.command_index = if count == 0 {
            0
        } else {
            self.command_index.min(count - 1)
        };
    }

    pub fn handle_event(&mut self, event: Event) {
        self.sync_command_state();
        if self.tree_selection.is_some() && matches!(event, Event::Mouse(_)) {
            return;
        }
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.handle_key(key);
            }
            Event::Paste(text) => self.editor.insert_str(&text),
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Resize(_, _) => self.clear_selection(),
            _ => {}
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if self.tree_selection.is_some() {
            self.handle_tree_key(key);
            return;
        }
        if key.code == KeyCode::Esc {
            self.should_quit = true;
            return;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.cancel();
            return;
        }

        match key.code {
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.pending_actions
                    .push_back(AppAction::OpenExternalEditor);
            }
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.show_thinking = !self.show_thinking;
                self.chat_scroll.preserve_bottom_on_next_layout();
                self.clear_selection();
            }
            KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.show_tool_content = !self.show_tool_content;
                self.chat_scroll.preserve_bottom_on_next_layout();
                self.clear_selection();
            }
            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.selected_text.is_some() {
                    self.pending_actions.push_back(AppAction::CopySelection);
                }
            }
            KeyCode::BackTab | KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.status.cycle_thinking_level();
            }
            KeyCode::PageUp if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.jump_to_user_prompt(false);
            }
            KeyCode::PageDown if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.jump_to_user_prompt(true);
            }
            KeyCode::PageUp => {
                self.scroll_chat_up(self.chat_scroll.viewport_height().max(1));
            }
            KeyCode::PageDown => {
                self.scroll_chat_down(self.chat_scroll.viewport_height().max(1));
            }
            KeyCode::Up if !self.command_candidates().is_empty() => {
                self.select_command(false);
            }
            KeyCode::Down if !self.command_candidates().is_empty() => {
                self.select_command(true);
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.editor.newline();
            }
            KeyCode::Enter if !self.command_candidates().is_empty() => {
                self.execute_command();
            }
            KeyCode::Enter => self.submit(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.clear();
            }
            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.delete_current_line();
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.move_home();
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.move_end();
            }
            KeyCode::Left if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.move_word_left();
            }
            KeyCode::Right if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.move_word_right();
            }
            KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
                self.editor.backspace_word();
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.editor.insert(character);
            }
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Left => self.editor.move_left(),
            KeyCode::Right => self.editor.move_right(),
            KeyCode::Up => self.editor.move_up(),
            KeyCode::Down => self.editor.move_down(),
            KeyCode::Home => {
                self.chat_scroll.scroll_to(0);
                self.chat_visible_start = 0;
            }
            KeyCode::End => {
                self.chat_scroll.scroll_to_bottom();
                self.chat_visible_start = self.chat_scroll.top();
            }
            _ => {}
        }
    }

    fn jump_to_user_prompt(&mut self, forward: bool) {
        let current = self.chat_visible_start;
        let target = if forward {
            self.user_prompt_rows
                .iter()
                .copied()
                .filter(|row| *row > current)
                .min()
        } else {
            self.user_prompt_rows
                .iter()
                .copied()
                .filter(|row| *row < current)
                .max()
        };
        if let Some(row) = target {
            self.chat_scroll.scroll_to(row);
            self.chat_visible_start = row;
        }
    }

    fn clear_selection(&mut self) {
        self.chat_selection = None;
        self.selected_text = None;
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_chat_up(MOUSE_SCROLL_LINES),
            MouseEventKind::ScrollDown => self.scroll_chat_down(MOUSE_SCROLL_LINES),
            MouseEventKind::Down(MouseButton::Left) => {
                self.selected_text = None;
                self.chat_selection = if self.chat_contains(mouse.column, mouse.row) {
                    self.position_from_mouse(mouse.column, mouse.row)
                        .map(ChatSelection::new)
                } else {
                    None
                };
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
                if self
                    .chat_selection
                    .as_ref()
                    .is_some_and(ChatSelection::is_empty)
                {
                    self.chat_selection = None;
                }
            }
            _ => {}
        }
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

    fn cancel(&mut self) {
        if !self.editor.is_empty() {
            self.editor.clear();
        } else if self.harness.is_running() {
            self.harness.cancel();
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
        let count = self.tree_entries().len();
        match key.code {
            KeyCode::Esc => self.tree_selection = None,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.tree_selection = None;
            }
            KeyCode::Up => {
                if let Some(selected) = &mut self.tree_selection {
                    *selected = selected.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                if let Some(selected) = &mut self.tree_selection {
                    *selected = (*selected + 1).min(count.saturating_sub(1));
                }
            }
            KeyCode::PageUp => {
                if let Some(selected) = &mut self.tree_selection {
                    *selected = selected.saturating_sub(5);
                }
            }
            KeyCode::PageDown => {
                if let Some(selected) = &mut self.tree_selection {
                    *selected = (*selected + 5).min(count.saturating_sub(1));
                }
            }
            KeyCode::Home => self.tree_selection = Some(0),
            KeyCode::End => self.tree_selection = Some(count.saturating_sub(1)),
            KeyCode::Enter => {
                let selected = self.tree_selection.unwrap_or(0);
                if let Some(entry) = self.tree_entries().get(selected) {
                    self.chat_scroll.scroll_to(entry.row);
                    self.chat_visible_start = entry.row;
                }
                self.tree_selection = None;
            }
            _ => {}
        }
    }

    fn select_command(&mut self, forward: bool) {
        let count = self.command_candidates().len();
        if count == 0 {
            return;
        }
        self.command_index = if forward {
            (self.command_index + 1) % count
        } else {
            self.command_index.checked_sub(1).unwrap_or(count - 1)
        };
    }

    fn execute_command(&mut self) {
        let Some(command) = self.command_candidates().get(self.command_index).copied() else {
            return;
        };
        self.editor.clear();
        self.command_filter.clear();
        self.command_index = 0;
        if command.name == "tree" {
            let count = self.tree_entries().len();
            self.tree_selection = Some(count.saturating_sub(1));
            self.tree_scroll = 0;
        } else {
            self.chat.push(commands::execute(command));
            self.chat_scroll.scroll_to_bottom();
        }
    }

    fn submit(&mut self) {
        if self.editor.text().trim().is_empty() {
            return;
        }
        self.clear_selection();
        let prompt = self.editor.take();
        let prompt = prompt.trim_end().to_owned();
        self.chat.push(ChatItem::User(prompt.clone()));
        self.chat_scroll.scroll_to_bottom();
        let responses = self.harness.submit(&prompt);
        self.chat.extend(responses);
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

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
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
    fn blank_prompts_are_not_submitted() {
        let mut app = App::new("qw".into());
        let initial_items = app.chat.len();
        app.handle_event(Event::Paste("  \n".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.chat.len(), initial_items);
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
    fn ctrl_pages_jump_between_user_prompts() {
        let mut app = App::new("qw".into());
        app.user_prompt_rows = vec![2, 8, 15];
        app.chat_scroll.update_metrics(30, 5);
        app.chat_scroll.scroll_to(10);
        app.chat_visible_start = 10;

        app.handle_event(key(KeyCode::PageUp, KeyModifiers::CONTROL));
        assert_eq!(app.chat_visible_start, 8);
        app.handle_event(key(KeyCode::PageUp, KeyModifiers::CONTROL));
        assert_eq!(app.chat_visible_start, 2);
        app.handle_event(key(KeyCode::PageDown, KeyModifiers::CONTROL));
        assert_eq!(app.chat_visible_start, 8);
        app.handle_event(key(KeyCode::PageDown, KeyModifiers::CONTROL));
        assert_eq!(app.chat_visible_start, 15);
        app.handle_event(key(KeyCode::PageDown, KeyModifiers::CONTROL));
        assert_eq!(app.chat_visible_start, 15);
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
    fn slash_commands_filter_and_execute_help() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("/h".into()));
        assert_eq!(app.command_candidates()[0].name, "help");
        app.handle_event(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.selected_command(), 0);
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.editor.is_empty());
        assert!(app.command_candidates().is_empty());
        let ChatItem::Assistant(help) = app.chat.last().unwrap() else {
            panic!("expected help response");
        };
        assert!(help.contains("| Key | Action |"));
        assert!(help.contains("Ctrl+G"));
    }

    #[test]
    fn tree_navigates_and_jumps_to_a_user_query() {
        let mut app = App::new("qw".into());
        app.user_prompt_rows = vec![2, 8, 15];
        app.handle_event(Event::Paste("/tree".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.selected_tree_entry(), Some(4));
        app.handle_event(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.selected_tree_entry(), Some(3));
        app.handle_event(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.selected_tree_entry(), Some(0));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.selected_tree_entry(), None);
        assert_eq!(app.chat_visible_start, 2);

        app.handle_event(Event::Paste("/tree".into()));
        app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.selected_tree_entry(), None);
        assert!(!app.should_quit());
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
    fn ctrl_o_toggles_tool_content() {
        let mut app = App::new("qw".into());
        assert!(!app.show_tool_content);
        app.handle_event(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(app.show_tool_content);
        app.handle_event(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(!app.show_tool_content);
    }

    #[test]
    fn ctrl_t_toggles_thinking_traces() {
        let mut app = App::new("qw".into());
        assert!(!app.show_thinking);
        app.handle_event(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(app.show_thinking);
        app.handle_event(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(!app.show_thinking);
    }

    #[test]
    fn external_editor_is_requested_and_thinking_cycles() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert_eq!(app.take_action(), Some(AppAction::OpenExternalEditor));
        assert_eq!(app.take_action(), None);

        assert_eq!(app.status.thinking_level, "high");
        app.handle_event(key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.status.thinking_level, "off");
        app.handle_event(key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.status.thinking_level, "low");
    }

    #[test]
    fn ctrl_arrows_and_alt_backspace_edit_words() {
        let mut app = App::new("qw".into());
        app.handle_event(Event::Paste("one two".into()));
        app.handle_event(key(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(app.editor.wrapped(80).cursor_column, 4);
        app.handle_event(key(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(app.editor.wrapped(80).cursor_column, 7);
        app.handle_event(key(KeyCode::Right, KeyModifiers::CONTROL));
        app.handle_event(key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.editor.text(), "one ");
    }

    #[test]
    fn escape_requests_quit() {
        let mut app = App::new("qw".into());
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.should_quit());
    }
}
