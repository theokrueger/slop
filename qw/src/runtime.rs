use std::io::{self, Stdout};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::app::{App, AppAction};
use crate::external_editor;
use crate::theme::Theme;

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);
const SPINNER_INTERVAL: Duration = Duration::from_millis(150);

struct CursorBlink {
    visible: bool,
    last_toggle: Instant,
}

impl CursorBlink {
    fn new() -> Self {
        Self {
            visible: true,
            last_toggle: Instant::now(),
        }
    }

    fn visible(&self) -> bool {
        self.visible
    }

    fn reset(&mut self) {
        self.visible = true;
        self.last_toggle = Instant::now();
    }

    fn tick(&mut self) {
        if self.last_toggle.elapsed() >= CURSOR_BLINK_INTERVAL {
            self.visible = !self.visible;
            self.last_toggle = Instant::now();
        }
    }
}
/// Branch names change outside the editor, so the status bar polls HEAD.
const GIT_BRANCH_INTERVAL: Duration = Duration::from_secs(2);

pub fn run(app: &mut App, theme: &Theme, editor_command: &str) -> Result<()> {
    TerminalSession::new()?.run(app, theme, editor_command)
}

struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    active: bool,
}

impl TerminalSession {
    fn new() -> Result<Self> {
        let backend = CrosstermBackend::new(io::stdout());
        let terminal = Terminal::new(backend).context("failed to initialize terminal")?;
        let mut session = Self {
            terminal,
            active: false,
        };
        session.enter_terminal()?;
        Ok(session)
    }

    fn enter_terminal(&mut self) -> Result<()> {
        if self.active {
            return Ok(());
        }
        enable_raw_mode().context("failed to enable terminal raw mode")?;
        if let Err(error) = execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            EnableFocusChange,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        ) {
            let _ = disable_raw_mode();
            let _ = execute!(
                self.terminal.backend_mut(),
                DisableMouseCapture,
                DisableBracketedPaste,
                DisableFocusChange,
                PopKeyboardEnhancementFlags,
                LeaveAlternateScreen,
            );
            let _ = self.terminal.show_cursor();
            return Err(error).context("failed to configure terminal");
        }
        self.active = true;
        self.terminal
            .hide_cursor()
            .context("failed to hide terminal cursor")?;
        Ok(())
    }

    fn leave_terminal(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        // Mark inactive before cleanup so Drop and error paths are idempotent.
        self.active = false;

        // Evaluate all operations even if an earlier one fails. Leaving a
        // terminal in raw mode or hiding its cursor makes recovery painful.
        let raw = disable_raw_mode().context("failed to disable terminal raw mode");
        let commands = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            DisableFocusChange,
            PopKeyboardEnhancementFlags,
            LeaveAlternateScreen,
        )
        .context("failed to restore terminal");
        let cursor = self
            .terminal
            .show_cursor()
            .context("failed to restore cursor");
        raw.and(commands).and(cursor)
    }

    fn draw(&mut self, app: &mut App, theme: &Theme) -> Result<()> {
        self.terminal
            .draw(|frame| crate::ui::draw(frame, app, theme))
            .context("failed to draw interface")?;
        Ok(())
    }

    fn run(&mut self, app: &mut App, theme: &Theme, editor_command: &str) -> Result<()> {
        let mut blink = CursorBlink::new();
        let mut last_spinner = Instant::now();
        let mut last_git = Instant::now() - GIT_BRANCH_INTERVAL;
        while !app.should_quit() {
            app.set_cursor_blink(blink.visible());
            if last_spinner.elapsed() >= SPINNER_INTERVAL {
                app.advance_spinner();
                last_spinner = Instant::now();
            }
            if last_git.elapsed() >= GIT_BRANCH_INTERVAL {
                app.refresh_git_branch();
                last_git = Instant::now();
            }
            app.poll_harness();
            app.poll_compaction();
            app.poll_goal();
            app.poll_asides();
            app.poll_subagents();
            app.poll_processes();
            app.poll_mcp();
            self.draw(app, theme)?;
            if event::poll(Duration::from_millis(50)).context("failed to poll terminal input")? {
                app.handle_event(event::read().context("failed to read terminal input")?);
                if app.take_cursor_blink_reset() {
                    blink.reset();
                    app.set_cursor_blink(blink.visible());
                }
                while let Some(action) = app.take_action() {
                    match action {
                        AppAction::OpenExternalEditor => {
                            self.edit_input(app, theme, editor_command)?;
                        }
                        AppAction::CopySelection => {
                            if let Some(text) = app.selected_text() {
                                execute!(self.terminal.backend_mut(), Print(osc52(text)))
                                    .context("failed to copy selection to clipboard")?;
                            }
                        }
                        AppAction::OpenUrl(url) => crate::open::url(&url),
                    }
                }
            }
            blink.tick();
        }
        Ok(())
    }

    fn edit_input(&mut self, app: &mut App, theme: &Theme, editor_command: &str) -> Result<()> {
        self.leave_terminal()?;
        let result = external_editor::edit_in(editor_command, app.editor.text(), app.session.cwd());
        // Always resume the TUI, including when launching or reading the
        // editor failed. The original prompt is replaced only on success.
        self.enter_terminal()?;
        // Leaving the alternate screen invalidates Ratatui's previous-buffer
        // diff. Clear and reset it so the next draw repaints every cell.
        self.terminal
            .clear()
            .context("failed to clear terminal after external editor")?;
        match result {
            Ok(content) => app.apply_external_edit(&content),
            Err(error) => app.show_error(format!("External editor failed: {error:#}")),
        }
        self.draw(app, theme)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.leave_terminal();
    }
}

fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", BASE64.encode(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_sequence_uses_base64_osc52() {
        assert_eq!(osc52("hello"), "\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(osc52("two\nlines"), "\x1b]52;c;dHdvCmxpbmVz\x07");
    }

    #[test]
    fn cursor_blink_reset_makes_it_solid_and_restarts_the_interval() {
        let mut blink = CursorBlink {
            visible: false,
            last_toggle: Instant::now() - Duration::from_secs(2),
        };
        blink.reset();
        assert!(blink.visible());
        assert!(blink.last_toggle.elapsed() < Duration::from_millis(100));

        blink.tick();
        assert!(blink.visible(), "reset restarts the blink interval");

        blink.last_toggle = Instant::now() - CURSOR_BLINK_INTERVAL;
        blink.tick();
        assert!(!blink.visible());
    }
}
