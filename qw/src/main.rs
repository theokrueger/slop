use std::io::{self, Stdout};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use qw::app::{App, AppAction};
use qw::config::{Config, InitConfigStatus};
use qw::external_editor;
use qw::theme::Theme;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

#[derive(Debug, Parser)]
#[command(name = "qw", version, about = "A minimal terminal coding harness")]
struct Cli {
    /// Create or reset ~/.config/qw.toml without starting the TUI
    #[arg(long)]
    init_config: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.init_config {
        let (path, status) = Config::init()?;
        match status {
            InitConfigStatus::Created => {
                println!("Created default configuration at {}", path.display());
            }
            InitConfigStatus::Overwritten => {
                println!("Replaced configuration at {}", path.display());
            }
            InitConfigStatus::AlreadyExists => {
                unreachable!("explicit init replaces existing files")
            }
        }
        return Ok(());
    }

    let config = Config::load()?;
    let theme = Theme::from(&config.theme);
    let mut app = App::new(directory_basename());
    let mut session = TerminalSession::new()?;
    session.run(&mut app, &theme, &config.editor)
}

fn directory_basename() -> String {
    let Ok(directory) = std::env::current_dir() else {
        return "unknown".into();
    };
    if directory == Path::new("/") {
        return "/".into();
    }
    directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| directory.display().to_string())
}

struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalSession {
    fn new() -> Result<Self> {
        let backend = CrosstermBackend::new(io::stdout());
        let terminal = Terminal::new(backend).context("failed to initialize terminal")?;
        let mut session = Self { terminal };
        session.enter_terminal()?;
        Ok(session)
    }

    fn enter_terminal(&mut self) -> Result<()> {
        enable_raw_mode().context("failed to enable terminal raw mode")?;
        if let Err(error) = execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        ) {
            let _ = disable_raw_mode();
            let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
            return Err(error).context("failed to configure terminal");
        }
        Ok(())
    }

    fn leave_terminal(&mut self) -> Result<()> {
        disable_raw_mode().context("failed to disable terminal raw mode")?;
        execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            PopKeyboardEnhancementFlags,
            LeaveAlternateScreen,
        )
        .context("failed to restore terminal")?;
        self.terminal
            .show_cursor()
            .context("failed to restore cursor")?;
        Ok(())
    }

    fn run(&mut self, app: &mut App, theme: &Theme, editor_command: &str) -> Result<()> {
        while !app.should_quit() {
            self.terminal
                .draw(|frame| qw::ui::draw(frame, app, theme))
                .context("failed to draw interface")?;

            if event::poll(Duration::from_millis(100)).context("failed to poll terminal input")? {
                app.handle_event(event::read().context("failed to read terminal input")?);
                if app.take_action() == Some(AppAction::OpenExternalEditor) {
                    self.edit_input(app, editor_command)?;
                }
            }
        }
        Ok(())
    }

    fn edit_input(&mut self, app: &mut App, editor_command: &str) -> Result<()> {
        self.leave_terminal()?;
        let result = external_editor::edit(editor_command, app.editor.text());
        // Always resume the TUI, including when launching or reading the
        // editor failed. The original prompt is replaced only on success.
        self.enter_terminal()?;
        // Leaving the alternate screen invalidates Ratatui's previous-buffer
        // diff. Clear and reset it so the next draw repaints every cell.
        self.terminal
            .clear()
            .context("failed to clear terminal after external editor")?;
        match result {
            Ok(content) => app.editor.set_text(&content),
            Err(error) => app.show_error(format!("External editor failed: {error:#}")),
        }
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.leave_terminal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_init_config_flag() {
        assert!(
            Cli::try_parse_from(["qw", "--init-config"])
                .unwrap()
                .init_config
        );
        assert!(!Cli::try_parse_from(["qw"]).unwrap().init_config);
        assert!(Cli::try_parse_from(["qw", "unexpected"]).is_err());
    }
}
