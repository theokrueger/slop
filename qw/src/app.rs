use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};

use crate::chat::ChatItem;
use crate::editor::Editor;
use crate::harness::{self, Status};

const MOUSE_SCROLL_LINES: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    OpenExternalEditor,
}

#[derive(Debug)]
pub struct App {
    pub chat: Vec<ChatItem>,
    pub editor: Editor,
    pub status: Status,
    pub show_thinking: bool,
    pub(crate) chat_scroll: usize,
    pub(crate) chat_view_height: usize,
    model_running: bool,
    pending_action: Option<AppAction>,
    should_quit: bool,
}

impl App {
    pub fn new(directory: String) -> Self {
        Self {
            chat: harness::dummy_conversation(),
            editor: Editor::default(),
            status: harness::dummy_status(directory),
            show_thinking: true,
            chat_scroll: 0,
            chat_view_height: 1,
            model_running: false,
            pending_action: None,
            should_quit: false,
        }
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn show_error(&mut self, message: impl Into<String>) {
        self.chat.push(ChatItem::Error(message.into()));
        self.chat_scroll = 0;
    }

    pub fn take_action(&mut self) -> Option<AppAction> {
        self.pending_action.take()
    }

    pub fn handle_event(&mut self, event: Event) {
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.handle_key(key);
            }
            Event::Paste(text) => self.editor.insert_str(&text),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll_chat_up(MOUSE_SCROLL_LINES),
                MouseEventKind::ScrollDown => self.scroll_chat_down(MOUSE_SCROLL_LINES),
                _ => {}
            },
            _ => {}
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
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
                self.pending_action = Some(AppAction::OpenExternalEditor);
            }
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.show_thinking = !self.show_thinking;
            }
            KeyCode::BackTab | KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.status.cycle_thinking_level();
            }
            KeyCode::PageUp => {
                self.scroll_chat_up(self.chat_view_height.max(1));
            }
            KeyCode::PageDown => {
                self.scroll_chat_down(self.chat_view_height.max(1));
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.editor.newline();
            }
            KeyCode::Enter => self.submit(),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.clear();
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
            KeyCode::Home => self.editor.move_home(),
            KeyCode::End => self.editor.move_end(),
            _ => {}
        }
    }

    fn cancel(&mut self) {
        if !self.editor.is_empty() {
            self.editor.clear();
        } else if self.model_running {
            harness::cancel();
            self.model_running = false;
        } else {
            self.should_quit = true;
        }
    }

    fn scroll_chat_up(&mut self, lines: usize) {
        self.chat_scroll = self.chat_scroll.saturating_add(lines);
    }

    fn scroll_chat_down(&mut self, lines: usize) {
        self.chat_scroll = self.chat_scroll.saturating_sub(lines);
    }

    fn submit(&mut self) {
        if self.editor.text().trim().is_empty() {
            return;
        }
        let prompt = self.editor.take();
        let prompt = prompt.trim_end().to_owned();
        self.chat.push(ChatItem::User(prompt.clone()));
        self.chat_scroll = 0;
        self.model_running = true;
        self.chat.push(harness::dummy_response(&prompt));
        self.model_running = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{MouseEvent, MouseEventKind};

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

        app.model_running = true;
        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.model_running);
        assert!(!app.should_quit());

        app.handle_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit());
    }

    #[test]
    fn chat_pages_and_mouse_wheel_scroll_from_the_bottom() {
        let mut app = App::new("qw".into());
        app.chat_view_height = 8;
        app.handle_event(key(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(app.chat_scroll, 8);
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.chat_scroll, 9);
        app.handle_event(key(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(app.chat_scroll, 1);
        app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.chat_scroll, 0);
    }

    #[test]
    fn ctrl_t_toggles_thinking_traces() {
        let mut app = App::new("qw".into());
        assert!(app.show_thinking);
        app.handle_event(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(!app.show_thinking);
        app.handle_event(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(app.show_thinking);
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
