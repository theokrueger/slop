//! The thin client: terminal output consumer and key forwarder.
//!
//! It owns no PTYs and no UI state. When it disconnects, the daemon keeps
//! every pane running.

use std::io::{self, Write};
use std::path::Path;

use anyhow::Context;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton as CtMouseButton, MouseEvent, MouseEventKind,
};
use crossterm::style::Print;
use crossterm::{cursor, execute, terminal};
use tokio::net::UnixStream;

use crate::protocol::{
    ClientMessage, KeyCodeMsg, KeyEventMsg, KeyModifiers as KeyMods, MouseButton, MouseEventMsg,
    MouseKind, PROTOCOL_VERSION, ServerMessage, read_message, write_message,
};

const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";

pub async fn run(socket: &Path) -> anyhow::Result<()> {
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("could not connect to {}", socket.display()))?;
    run_stream(stream).await
}

pub async fn run_stream(stream: UnixStream) -> anyhow::Result<()> {
    // crossterm reports `(columns, rows)`; mmux's protocol uses rows first.
    let (rows, cols) = dimensions(terminal::size().context("could not read the terminal size")?);
    let (gpm_tx, mut gpm_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut gpm_active = start_gpm(gpm_tx);
    let mut guard = TerminalGuard::enter(!gpm_active)?;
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
        Some(ServerMessage::Draw { .. })
        | Some(ServerMessage::Clipboard { .. })
        | Some(ServerMessage::Pong)
        | None => {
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
                        if let Some(key) = convert_key(key) {
                            write_message(&mut writer, &ClientMessage::Key { key })
                                .await
                                .context("could not send input")?;
                        }
                    }
                    Event::Paste(text) => {
                        write_message(&mut writer, &ClientMessage::Paste { text })
                            .await
                            .context("could not send paste")?;
                    }
                    Event::Mouse(mouse) => {
                        if let Some(mouse) = convert_mouse(mouse) {
                            write_message(&mut writer, &ClientMessage::Mouse { mouse })
                                .await
                                .context("could not send mouse input")?;
                        }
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
                    Some(ServerMessage::Clipboard { text }) => {
                        let mut stdout = io::stdout().lock();
                        write!(stdout, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
                        stdout.flush()?;
                    }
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
            mouse = gpm_rx.recv(), if gpm_active => {
                match mouse {
                    Some(mouse) => {
                        write_message(&mut writer, &ClientMessage::Mouse { mouse })
                            .await
                            .context("could not send mouse input")?;
                    }
                    None => gpm_active = false,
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
    fn enter(mouse: bool) -> anyhow::Result<Self> {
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
        if mouse && let Err(err) = execute!(io::stdout(), Print(MOUSE_ON)) {
            Self { active: true }.restore();
            return Err(err).context("could not enable mouse reporting");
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
            Print(MOUSE_OFF),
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

fn convert_mouse(event: MouseEvent) -> Option<MouseEventMsg> {
    let (kind, button) = match event.kind {
        MouseEventKind::Down(button) => (MouseKind::Down, convert_button(button)),
        MouseEventKind::Up(button) => (MouseKind::Up, convert_button(button)),
        MouseEventKind::Drag(button) => (MouseKind::Drag, convert_button(button)),
        MouseEventKind::ScrollUp => (MouseKind::ScrollUp, MouseButton::None),
        MouseEventKind::ScrollDown => (MouseKind::ScrollDown, MouseButton::None),
        _ => return None,
    };
    Some(MouseEventMsg {
        kind,
        column: event.column,
        row: event.row,
        button,
        modifiers: convert_modifiers(event.modifiers),
    })
}

fn convert_modifiers(modifiers: KeyModifiers) -> KeyMods {
    KeyMods {
        control: modifiers.contains(KeyModifiers::CONTROL),
        alt: modifiers.contains(KeyModifiers::ALT),
        shift: modifiers.contains(KeyModifiers::SHIFT),
    }
}

fn convert_button(button: CtMouseButton) -> MouseButton {
    match button {
        CtMouseButton::Left => MouseButton::Left,
        CtMouseButton::Right => MouseButton::Right,
        CtMouseButton::Middle => MouseButton::Middle,
    }
}

#[cfg(target_os = "linux")]
const GPM_HARD: u16 = 0x100;
#[cfg(target_os = "linux")]
const GPM_SHIFT: u16 = 1;

/// Capture every non-Shift mouse event for panes and click-to-focus, while
/// leaving Shift+mouse to gpm's built-in selection handler.
#[cfg(target_os = "linux")]
fn gpm_masks() -> [u16; 4] {
    [u16::MAX, !GPM_HARD, 0, !GPM_SHIFT]
}

#[cfg(target_os = "linux")]
fn start_gpm(tx: tokio::sync::mpsc::UnboundedSender<MouseEventMsg>) -> bool {
    use std::io::Read;

    if std::env::var("TERM").as_deref() != Ok("linux") {
        return false;
    }
    let Some(vc) = gpm_vc() else {
        return false;
    };
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect("/dev/gpmctl") else {
        return false;
    };
    let mut connect = Vec::with_capacity(20);
    for field in gpm_masks() {
        connect.extend_from_slice(&field.to_ne_bytes());
    }
    connect.extend_from_slice(&(std::process::id() as i32).to_ne_bytes());
    connect.extend_from_slice(&vc.to_ne_bytes());
    if stream.write_all(&connect).is_err() {
        return false;
    }
    std::thread::Builder::new()
        .name("mmux-gpm".into())
        .spawn(move || {
            let mut bytes = [0u8; 28];
            loop {
                if stream.read_exact(&mut bytes).is_err() {
                    break;
                }
                if let Some(mouse) = parse_gpm(&bytes)
                    && tx.send(mouse).is_err()
                {
                    break;
                }
            }
        })
        .is_ok()
}

#[cfg(not(target_os = "linux"))]
fn start_gpm(_tx: tokio::sync::mpsc::UnboundedSender<MouseEventMsg>) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn gpm_vc() -> Option<i32> {
    let path = std::fs::read_link("/proc/self/fd/0").ok()?;
    let name = path.file_name()?.to_str()?;
    name.strip_prefix("tty")?.parse().ok()
}

#[cfg(target_os = "linux")]
fn parse_gpm(bytes: &[u8; 28]) -> Option<MouseEventMsg> {
    let buttons = bytes[0];
    let modifiers = bytes[1];
    let x = i16::from_ne_bytes([bytes[8], bytes[9]]);
    let y = i16::from_ne_bytes([bytes[10], bytes[11]]);
    let event_type = u32::from_ne_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let wheel = i16::from_ne_bytes([bytes[26], bytes[27]]);
    let column = (x.max(1) - 1) as u16;
    let row = (y.max(1) - 1) as u16;
    let modifiers = KeyMods {
        control: modifiers & 4 != 0,
        alt: modifiers & 8 != 0,
        shift: modifiers & 1 != 0,
    };
    let scroll = if wheel > 0 {
        Some(MouseKind::ScrollUp)
    } else if wheel < 0 {
        Some(MouseKind::ScrollDown)
    } else if buttons & 16 != 0 {
        Some(MouseKind::ScrollUp)
    } else if buttons & 32 != 0 {
        Some(MouseKind::ScrollDown)
    } else {
        None
    };
    if let Some(kind) = scroll {
        return Some(MouseEventMsg {
            kind,
            column,
            row,
            button: MouseButton::None,
            modifiers,
        });
    }
    let kind = match event_type & 0x0f {
        4 => MouseKind::Down,
        8 => MouseKind::Up,
        2 => MouseKind::Drag,
        _ => return None,
    };
    let button = if buttons & 4 != 0 {
        MouseButton::Left
    } else if buttons & 2 != 0 {
        MouseButton::Middle
    } else if buttons & 1 != 0 {
        MouseButton::Right
    } else {
        MouseButton::None
    };
    Some(MouseEventMsg {
        kind,
        column,
        row,
        button,
        modifiers,
    })
}

/// Translate one terminal event into a protocol key, or `None` for keys a
/// character terminal has no bytes for: media, modifier, lock, print and keypad
/// keys have neither an encoding to forward nor a binding of their own.
/// Base64 for OSC 52 clipboard payloads; the standard alphabet with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = u32::from(chunk[0]);
        let b = u32::from(chunk.get(1).copied().unwrap_or(0));
        let c = u32::from(chunk.get(2).copied().unwrap_or(0));
        let bits = (a << 16) | (b << 8) | c;
        for shift in [18, 12] {
            encoded.push(ALPHABET[(bits >> shift) as usize & 63] as char);
        }
        let tail = [(bits >> 6) as usize & 63, bits as usize & 63];
        for (index, symbol) in tail.into_iter().enumerate() {
            encoded.push(if index < chunk.len() - 1 {
                ALPHABET[symbol] as char
            } else {
                '='
            });
        }
    }
    encoded
}

fn convert_key(key: KeyEvent) -> Option<KeyEventMsg> {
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
        KeyCode::CapsLock
        | KeyCode::ScrollLock
        | KeyCode::NumLock
        | KeyCode::PrintScreen
        | KeyCode::Pause
        | KeyCode::Menu
        | KeyCode::KeypadBegin
        | KeyCode::Media(_)
        | KeyCode::Modifier(_) => return None,
    };
    Some(KeyEventMsg::new(code, convert_modifiers(key.modifiers)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn converts_mouse_events_to_protocol_messages() {
        let event = MouseEvent {
            kind: MouseEventKind::Down(CtMouseButton::Left),
            column: 7,
            row: 3,
            modifiers: KeyModifiers::CONTROL,
        };
        let converted = convert_mouse(event).unwrap();
        assert_eq!(converted.kind, MouseKind::Down);
        assert_eq!(converted.button, MouseButton::Left);
        assert_eq!(converted.column, 7);
        assert_eq!(converted.row, 3);
        assert!(converted.modifiers.control);
        assert!(
            convert_mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
            .is_none()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gpm_masks_reserve_shift_for_selection() {
        let [event, default, min, max] = gpm_masks();
        assert_eq!(event, u16::MAX);
        assert_eq!(default & GPM_HARD, 0);
        assert_ne!(default, 0);
        assert_eq!(min, 0);
        assert_eq!(max & GPM_SHIFT, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_gpm_click_and_scroll() {
        let mut bytes = [0u8; 28];
        bytes[0] = 4; // left button
        bytes[8..10].copy_from_slice(&3i16.to_ne_bytes());
        bytes[10..12].copy_from_slice(&4i16.to_ne_bytes());
        bytes[12..16].copy_from_slice(&4u32.to_ne_bytes());
        let click = parse_gpm(&bytes).unwrap();
        assert_eq!(click.kind, MouseKind::Down);
        assert_eq!(click.button, MouseButton::Left);
        assert_eq!((click.column, click.row), (2, 3));

        bytes[0] = 0;
        bytes[12..16].copy_from_slice(&1u32.to_ne_bytes());
        bytes[26..28].copy_from_slice(&1i16.to_ne_bytes());
        assert_eq!(parse_gpm(&bytes).unwrap().kind, MouseKind::ScrollUp);
    }

    #[test]
    fn base64_pads_and_encodes_for_osc_52() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"hello\nworld"), "aGVsbG8Kd29ybGQ=");
    }

    #[test]
    fn converts_terminal_dimensions_from_columns_rows() {
        assert_eq!(dimensions((120, 40)), (40, 120));
        assert_eq!(dimensions((80, 24)), (24, 80));
    }

    #[test]
    fn converts_crossterm_keys() {
        assert_eq!(
            convert_key(key(KeyCode::Char('x'), KeyModifiers::CONTROL))
                .map(|key| (key.code, key.modifiers.control)),
            Some((KeyCodeMsg::Char('x'), true))
        );
        assert_eq!(
            convert_key(key(KeyCode::F(5), KeyModifiers::NONE)).map(|key| key.code),
            Some(KeyCodeMsg::F(5))
        );
    }

    #[test]
    fn drops_keys_a_terminal_cannot_encode() {
        for code in [
            KeyCode::CapsLock,
            KeyCode::ScrollLock,
            KeyCode::NumLock,
            KeyCode::PrintScreen,
            KeyCode::Pause,
            KeyCode::Menu,
            KeyCode::KeypadBegin,
            KeyCode::Media(crossterm::event::MediaKeyCode::Play),
            KeyCode::Modifier(crossterm::event::ModifierKeyCode::LeftShift),
        ] {
            assert!(
                convert_key(key(code, KeyModifiers::NONE)).is_none(),
                "{code:?}"
            );
        }
    }

    #[test]
    fn control_keys_reach_the_pane_as_control_bytes() {
        // A terminal sends `C-/` as 0x1f, which crossterm decodes as Ctrl+7.
        // Clients decode and the daemon re-encodes, so the round trip has to
        // land back on 0x1f or emacs never sees the key.
        for (code, byte) in [
            (KeyCode::Char('7'), 0x1f),
            (KeyCode::Char('6'), 0x1e),
            (KeyCode::Char('/'), 0x1f),
            (KeyCode::Char('_'), 0x1f),
            (KeyCode::Char('a'), 0x01),
        ] {
            let bytes = convert_key(key(code, KeyModifiers::CONTROL)).map(|key| key.to_bytes());
            assert_eq!(bytes, Some(vec![byte]), "{code:?}");
        }
    }
}
