//! The thin client: terminal output consumer and key forwarder.
//!
//! It owns no PTYs and no UI state. When it disconnects, the daemon keeps
//! every pane running.

use std::io::{self, Write};
use std::path::Path;

use anyhow::Context;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::{cursor, execute, terminal};
use tokio::net::UnixStream;

use crate::protocol::{
    ClientMessage, KeyCodeMsg, KeyEventMsg, KeyModifiers as KeyMods, PROTOCOL_VERSION,
    ServerMessage, read_message, write_message,
};

pub async fn run(socket: &Path) -> anyhow::Result<()> {
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("could not connect to {}", socket.display()))?;
    run_stream(stream).await
}

pub async fn run_stream(stream: UnixStream) -> anyhow::Result<()> {
    // crossterm reports `(columns, rows)`; mmux's protocol uses rows first.
    let (rows, cols) = dimensions(terminal::size().context("could not read the terminal size")?);
    let mut guard = TerminalGuard::enter()?;
    let (mut reader, mut writer) = tokio::io::split(stream);

    write_message(
        &mut writer,
        &ClientMessage::Hello {
            version: PROTOCOL_VERSION,
            rows,
            cols,
        },
    )
    .await
    .context("could not send the handshake")?;

    let welcome = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        read_message::<_, ServerMessage>(&mut reader),
    )
    .await
    .context("timed out waiting for the mmux daemon")??;
    match welcome {
        Some(ServerMessage::Welcome { version }) if version == PROTOCOL_VERSION => {}
        Some(ServerMessage::Welcome { version }) => {
            anyhow::bail!("daemon speaks protocol {version}, client expects {PROTOCOL_VERSION}");
        }
        Some(ServerMessage::Close { reason }) => anyhow::bail!("{reason}"),
        Some(ServerMessage::Draw { .. }) | Some(ServerMessage::Pong) | None => {
            anyhow::bail!("unexpected handshake response")
        }
    }

    // Read server messages in their own task. A `select!` directly over
    // `read_message` could cancel a partial message whenever a terminal event
    // arrives, corrupting the stream.
    let (server_tx, mut server_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(message)) = read_message::<_, ServerMessage>(&mut reader).await {
            if server_tx.send(message).is_err() {
                break;
            }
        }
    });

    let (terminal_tx, mut terminal_rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("mmux-terminal-events".into())
        .spawn(move || {
            loop {
                match crossterm::event::read() {
                    Ok(event) => {
                        if terminal_tx.send(event).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        })
        .context("could not start the terminal reader")?;

    let mut detached = false;
    loop {
        tokio::select! {
            event = terminal_rx.recv() => {
                let Some(event) = event else { break };
                match event {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        let key = convert_key(key);
                        write_message(&mut writer, &ClientMessage::Key { key })
                            .await
                            .context("could not send input")?;
                    }
                    Event::Paste(text) => {
                        write_message(&mut writer, &ClientMessage::Paste { text })
                            .await
                            .context("could not send paste")?;
                    }
                    Event::Resize(cols, rows) => {
                        let (rows, cols) = dimensions((cols, rows));
                        write_message(&mut writer, &ClientMessage::Resize { rows, cols })
                            .await
                            .context("could not send resize")?;
                    }
                    _ => {}
                }
            }
            message = server_rx.recv() => {
                match message {
                    Some(ServerMessage::Draw { data }) => {
                        let mut stdout = io::stdout().lock();
                        stdout.write_all(data.as_bytes())?;
                        stdout.flush()?;
                    }
                    Some(ServerMessage::Close { .. }) => {
                        detached = true;
                        break;
                    }
                    Some(ServerMessage::Welcome { .. }) | Some(ServerMessage::Pong) => {}
                    None => break,
                }
            }
        }
    }

    guard.restore();
    if detached {
        Ok(())
    } else {
        anyhow::bail!("the mmux daemon disconnected")
    }
}

struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn enter() -> anyhow::Result<Self> {
        terminal::enable_raw_mode().context("could not enable raw mode")?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            terminal::EnterAlternateScreen,
            EnableBracketedPaste,
            terminal::Clear(terminal::ClearType::All),
            cursor::Hide
        ) {
            let _ = terminal::disable_raw_mode();
            return Err(err).context("could not initialise the terminal");
        }
        Ok(Self { active: true })
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            DisableBracketedPaste,
            terminal::Clear(terminal::ClearType::All),
            terminal::LeaveAlternateScreen,
            cursor::Show,
            crossterm::style::ResetColor
        );
        let _ = terminal::disable_raw_mode();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Converts crossterm's `(columns, rows)` pair to the protocol's `(rows, cols)`.
fn dimensions((cols, rows): (u16, u16)) -> (u16, u16) {
    (rows, cols)
}

fn convert_key(key: KeyEvent) -> KeyEventMsg {
    let code = match key.code {
        KeyCode::Char(c) => KeyCodeMsg::Char(c),
        KeyCode::Backspace => KeyCodeMsg::Backspace,
        KeyCode::Enter => KeyCodeMsg::Enter,
        KeyCode::Left => KeyCodeMsg::Left,
        KeyCode::Right => KeyCodeMsg::Right,
        KeyCode::Up => KeyCodeMsg::Up,
        KeyCode::Down => KeyCodeMsg::Down,
        KeyCode::Home => KeyCodeMsg::Home,
        KeyCode::End => KeyCodeMsg::End,
        KeyCode::PageUp => KeyCodeMsg::PageUp,
        KeyCode::PageDown => KeyCodeMsg::PageDown,
        KeyCode::Tab => KeyCodeMsg::Tab,
        KeyCode::BackTab => KeyCodeMsg::BackTab,
        KeyCode::Delete => KeyCodeMsg::Delete,
        KeyCode::Insert => KeyCodeMsg::Insert,
        KeyCode::F(number) => KeyCodeMsg::F(number),
        KeyCode::Esc => KeyCodeMsg::Esc,
        KeyCode::Null => KeyCodeMsg::Null,
        _ => KeyCodeMsg::Other,
    };
    KeyEventMsg::new(
        code,
        KeyMods {
            control: key.modifiers.contains(KeyModifiers::CONTROL),
            alt: key.modifiers.contains(KeyModifiers::ALT),
            shift: key.modifiers.contains(KeyModifiers::SHIFT),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn converts_terminal_dimensions_from_columns_rows() {
        assert_eq!(dimensions((120, 40)), (40, 120));
        assert_eq!(dimensions((80, 24)), (24, 80));
    }

    #[test]
    fn converts_crossterm_keys() {
        let converted = convert_key(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(converted.code, KeyCodeMsg::Char('x'));
        assert!(converted.modifiers.control);
        let converted = convert_key(key(KeyCode::F(5), KeyModifiers::NONE));
        assert_eq!(converted.code, KeyCodeMsg::F(5));
    }
}
