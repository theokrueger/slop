//! Wire protocol between the daemon and its clients.
//!
//! Messages are length-prefixed JSON. Frames are diffs of the server-rendered
//! ratatui buffer, so a client is a thin terminal renderer and all UI state
//! (projects, focus, overlays) lives in one place.

use std::io;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Refuse absurd messages rather than allocating unbounded memory.
const MAX_MESSAGE_BYTES: u32 = 64 * 1024 * 1024;

pub const PROTOCOL_VERSION: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyModifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
}

impl KeyModifiers {
    pub const NONE: Self = Self {
        control: false,
        alt: false,
        shift: false,
    };

    pub fn is_none(&self) -> bool {
        !self.control && !self.alt && !self.shift
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseKind {
    Down,
    Up,
    Drag,
    ScrollUp,
    ScrollDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseEventMsg {
    pub kind: MouseKind,
    pub column: u16,
    pub row: u16,
    pub button: MouseButton,
    pub modifiers: KeyModifiers,
}

impl MouseEventMsg {
    /// Encodes an SGR mouse report for a pane-local position (1-based).
    pub fn sgr(&self, column: u16, row: u16) -> String {
        let mut code = match self.kind {
            MouseKind::ScrollUp => 64,
            MouseKind::ScrollDown => 65,
            _ => match self.button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                MouseButton::None => 3,
            },
        };
        if matches!(self.kind, MouseKind::Drag) {
            code += 32;
        }
        if self.modifiers.shift {
            code += 4;
        }
        if self.modifiers.alt {
            code += 8;
        }
        if self.modifiers.control {
            code += 16;
        }
        let suffix = if matches!(self.kind, MouseKind::Up) {
            'm'
        } else {
            'M'
        };
        format!("\x1b[<{code};{};{}{suffix}", column.max(1), row.max(1))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyCodeMsg {
    Backspace,
    Enter,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Tab,
    BackTab,
    Delete,
    Insert,
    F(u8),
    Char(char),
    Null,
    Esc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEventMsg {
    pub code: KeyCodeMsg,
    pub modifiers: KeyModifiers,
}

impl KeyEventMsg {
    pub fn new(code: KeyCodeMsg, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    pub fn plain(code: KeyCodeMsg) -> Self {
        Self::new(code, KeyModifiers::NONE)
    }

    pub fn is_control(&self, ch: char) -> bool {
        self.modifiers.control
            && matches!(&self.code, KeyCodeMsg::Char(c) if c.eq_ignore_ascii_case(&ch))
    }

    /// The bytes a terminal would receive for this key.
    pub fn to_bytes(&self) -> Vec<u8> {
        match &self.code {
            KeyCodeMsg::Char(c) => char_bytes(*c, &self.modifiers),
            KeyCodeMsg::Enter if self.modifiers.shift => {
                // Legacy terminal input cannot represent Shift+Enter. Use the
                // CSI u form understood by programs that request enhanced
                // keys; plain and Alt+Enter retain their traditional bytes.
                format!("\x1b[13;{}u", modifiers_param(&self.modifiers)).into_bytes()
            }
            KeyCodeMsg::Enter => with_alt(vec![b'\r'], &self.modifiers),
            KeyCodeMsg::Tab => {
                let bytes = if self.modifiers.shift {
                    b"\x1b[Z".to_vec()
                } else {
                    vec![b'\t']
                };
                with_alt(bytes, &self.modifiers)
            }
            KeyCodeMsg::BackTab => b"\x1b[Z".to_vec(),
            KeyCodeMsg::Backspace => with_alt(vec![0x7f], &self.modifiers),
            KeyCodeMsg::Esc => with_alt(vec![0x1b], &self.modifiers),
            KeyCodeMsg::Null => vec![0],
            KeyCodeMsg::Left => cursor_key(b'D', &self.modifiers),
            KeyCodeMsg::Right => cursor_key(b'C', &self.modifiers),
            KeyCodeMsg::Up => cursor_key(b'A', &self.modifiers),
            KeyCodeMsg::Down => cursor_key(b'B', &self.modifiers),
            KeyCodeMsg::Home => modified_letter(b'H', &self.modifiers),
            KeyCodeMsg::End => modified_letter(b'F', &self.modifiers),
            KeyCodeMsg::Insert => modified_tilde(2, &self.modifiers),
            KeyCodeMsg::Delete => modified_tilde(3, &self.modifiers),
            KeyCodeMsg::PageUp => modified_tilde(5, &self.modifiers),
            KeyCodeMsg::PageDown => modified_tilde(6, &self.modifiers),
            KeyCodeMsg::F(n) => function_key(*n, &self.modifiers),
        }
    }
}

fn modifiers_param(modifiers: &KeyModifiers) -> u8 {
    1 + u8::from(modifiers.shift) + u8::from(modifiers.alt) * 2 + u8::from(modifiers.control) * 4
}

/// Terminals signal Alt by prefixing a key's bytes with ESC, so `Alt+Backspace`
/// is `\x1b\x7f` (`M-DEL`, readline's `backward-kill-word`) rather than `\x7f`.
fn with_alt(mut bytes: Vec<u8>, modifiers: &KeyModifiers) -> Vec<u8> {
    if modifiers.alt {
        bytes.insert(0, 0x1b);
    }
    bytes
}

fn char_bytes(c: char, modifiers: &KeyModifiers) -> Vec<u8> {
    let mut bytes = Vec::new();
    if modifiers.alt {
        bytes.push(0x1b);
    }
    if modifiers.control {
        let code = c as u32;
        let control = match c {
            'a'..='z' => Some(c as u8 - b'a' + 1),
            'A'..='Z' => Some(c as u8 - b'A' + 1),
            '@' | ' ' => Some(0),
            '?' => Some(0x7f),
            '['..='_' => Some(code as u8 & 0x1f),
            // Terminals have no control byte for most digits, so crossterm
            // decodes the bytes 0x1c..=0x1f as Ctrl+4..=Ctrl+7. Undoing that is
            // what makes `C-/` reach the pane as the `C-_` byte: most terminals
            // send both as 0x1f, and emacs and readline bind that byte.
            '4'..='7' => Some(code as u8 - b'4' + 0x1c),
            // A terminal speaking the CSI u protocol reports the codepoint
            // instead, so `C-/` arrives as a plain slash and needs the same
            // treatment as `C-_`.
            '/' => Some(0x1f),
            _ => None,
        };
        if let Some(control) = control {
            bytes.push(control);
            return bytes;
        }
    }
    let mut buffer = [0u8; 4];
    bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
    bytes
}

fn cursor_key(letter: u8, modifiers: &KeyModifiers) -> Vec<u8> {
    let modifier = modifiers_param(modifiers);
    if modifier == 1 {
        vec![0x1b, b'[', letter]
    } else {
        format!("\x1b[1;{modifier}{}", letter as char).into_bytes()
    }
}

fn modified_tilde(number: u8, modifiers: &KeyModifiers) -> Vec<u8> {
    let modifier = modifiers_param(modifiers);
    if modifier == 1 {
        format!("\x1b[{number}~").into_bytes()
    } else {
        format!("\x1b[{number};{modifier}~").into_bytes()
    }
}

fn modified_letter(letter: u8, modifiers: &KeyModifiers) -> Vec<u8> {
    let modifier = modifiers_param(modifiers);
    if modifier == 1 {
        vec![0x1b, b'[', letter]
    } else {
        format!("\x1b[1;{modifier}{}", letter as char).into_bytes()
    }
}

fn function_key(number: u8, modifiers: &KeyModifiers) -> Vec<u8> {
    let modifier = modifiers_param(modifiers);
    let base: &[u8] = match number {
        1 => b"\x1bOP",
        2 => b"\x1bOQ",
        3 => b"\x1bOR",
        4 => b"\x1bOS",
        5 => b"\x1b[15~",
        6 => b"\x1b[17~",
        7 => b"\x1b[18~",
        8 => b"\x1b[19~",
        9 => b"\x1b[20~",
        10 => b"\x1b[21~",
        11 => b"\x1b[23~",
        12 => b"\x1b[24~",
        // xterm's extended keys; crossterm decodes `CSI 25~` and friends as
        // F13-F17, so dropping them would lose keys a terminal can send.
        13 => b"\x1b[25~",
        14 => b"\x1b[26~",
        15 => b"\x1b[28~",
        16 => b"\x1b[29~",
        17 => b"\x1b[31~",
        18 => b"\x1b[32~",
        19 => b"\x1b[33~",
        20 => b"\x1b[34~",
        _ => return Vec::new(),
    };
    if modifier == 1 {
        return base.to_vec();
    }
    // xterm form: CSI 1 ; modifier P/Q/R/S for F1-F4, or CSI number ; modifier ~
    let text = String::from_utf8_lossy(base);
    match number {
        1..=4 => format!("\x1b[1;{modifier}{}", &text[2..]).into_bytes(),
        _ => {
            let digits: String = text.chars().filter(char::is_ascii_digit).collect();
            format!("\x1b[{digits};{modifier}~").into_bytes()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMessage {
    Hello {
        version: u32,
        rows: u16,
        cols: u16,
    },
    /// Readiness probe. The daemon answers `Pong` without creating a client.
    Ping,
    Key {
        key: KeyEventMsg,
    },
    Paste {
        text: String,
    },
    Mouse {
        mouse: MouseEventMsg,
    },
    Resize {
        rows: u16,
        cols: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMessage {
    Welcome {
        version: u32,
    },
    /// Readiness probe response.
    Pong,
    /// A terminal escape-sequence stream. The daemon owns the screen and sends
    /// only what a terminal needs to display it, like a tmux server.
    Draw {
        data: String,
    },
    Close {
        reason: String,
    },
    /// Text this client should put on the system clipboard, as OSC 52.
    Clipboard {
        text: String,
    },
}

pub async fn read_message<R, T>(reader: &mut R) -> io::Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut length = [0u8; 4];
    match reader.read_exact(&mut length).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let length = u32::from_le_bytes(length);
    if length == 0 || length > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid message length {length}"),
        ));
    }
    let mut payload = vec![0u8; length as usize];
    reader.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

pub async fn write_message<W, T>(writer: &mut W, message: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(message)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if payload.len() > MAX_MESSAGE_BYTES as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    writer
        .write_all(&(payload.len() as u32).to_le_bytes())
        .await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCodeMsg) -> KeyEventMsg {
        KeyEventMsg::plain(code)
    }

    fn ctrl(c: char) -> KeyEventMsg {
        KeyEventMsg::new(
            KeyCodeMsg::Char(c),
            KeyModifiers {
                control: true,
                alt: false,
                shift: false,
            },
        )
    }

    #[test]
    fn encodes_common_keys() {
        assert_eq!(ctrl('x').to_bytes(), vec![0x18]);
        assert_eq!(key(KeyCodeMsg::Enter).to_bytes(), vec![b'\r']);
        assert_eq!(key(KeyCodeMsg::Backspace).to_bytes(), vec![0x7f]);
        assert_eq!(key(KeyCodeMsg::Up).to_bytes(), b"\x1b[A".to_vec());
        assert_eq!(key(KeyCodeMsg::Delete).to_bytes(), b"\x1b[3~".to_vec());
        assert_eq!(key(KeyCodeMsg::F(1)).to_bytes(), b"\x1bOP".to_vec());
        assert_eq!(key(KeyCodeMsg::F(5)).to_bytes(), b"\x1b[15~".to_vec());
    }

    #[test]
    fn encodes_extended_function_keys() {
        assert_eq!(key(KeyCodeMsg::F(13)).to_bytes(), b"\x1b[25~".to_vec());
        assert_eq!(key(KeyCodeMsg::F(17)).to_bytes(), b"\x1b[31~".to_vec());
        assert_eq!(key(KeyCodeMsg::F(20)).to_bytes(), b"\x1b[34~".to_vec());
        // F21 and up only exist in the kitty protocol, where they carry no
        // legacy encoding, so there are no bytes to forward.
        assert_eq!(key(KeyCodeMsg::F(21)).to_bytes(), Vec::<u8>::new());
    }

    #[test]
    fn encodes_control_punctuation() {
        // Ctrl+4..=Ctrl+7 is how crossterm reports the bytes 0x1c..=0x1f, so
        // `C-/` (0x1f on the wire) has to come back out as that byte.
        for (digit, byte) in [('4', 0x1c), ('5', 0x1d), ('6', 0x1e), ('7', 0x1f)] {
            assert_eq!(ctrl(digit).to_bytes(), vec![byte], "C-{digit}");
        }
        // The same byte, spelled the way terminals without CSI u report it.
        assert_eq!(ctrl('_').to_bytes(), vec![0x1f]);
        assert_eq!(ctrl('/').to_bytes(), vec![0x1f]);
        assert_eq!(ctrl('\\').to_bytes(), vec![0x1c]);
        assert_eq!(ctrl(']').to_bytes(), vec![0x1d]);
        assert_eq!(ctrl('^').to_bytes(), vec![0x1e]);
        assert_eq!(ctrl('@').to_bytes(), vec![0]);
        assert_eq!(ctrl('?').to_bytes(), vec![0x7f]);
    }

    #[test]
    fn encodes_modified_arrows() {
        let key = KeyEventMsg::new(
            KeyCodeMsg::Up,
            KeyModifiers {
                control: true,
                alt: false,
                shift: false,
            },
        );
        assert_eq!(key.to_bytes(), b"\x1b[1;5A".to_vec());
    }

    #[test]
    fn shifted_enter_uses_csi_u_without_changing_plain_enter() {
        let shifted = KeyEventMsg::new(
            KeyCodeMsg::Enter,
            KeyModifiers {
                control: false,
                alt: false,
                shift: true,
            },
        );
        assert_eq!(shifted.to_bytes(), b"\x1b[13;2u");
        assert_eq!(key(KeyCodeMsg::Enter).to_bytes(), b"\r");
    }

    #[test]
    fn encodes_alt_prefixed_named_keys() {
        let alt = KeyModifiers {
            control: false,
            alt: true,
            shift: false,
        };
        assert_eq!(
            KeyEventMsg::new(KeyCodeMsg::Backspace, alt).to_bytes(),
            b"\x1b\x7f".to_vec()
        );
        assert_eq!(
            KeyEventMsg::new(KeyCodeMsg::Enter, alt).to_bytes(),
            b"\x1b\r".to_vec()
        );
        assert_eq!(
            KeyEventMsg::new(KeyCodeMsg::Tab, alt).to_bytes(),
            b"\x1b\t".to_vec()
        );
        assert_eq!(
            KeyEventMsg::new(KeyCodeMsg::Esc, alt).to_bytes(),
            b"\x1b\x1b".to_vec()
        );
        let alt_shift = KeyModifiers {
            control: false,
            alt: true,
            shift: true,
        };
        assert_eq!(
            KeyEventMsg::new(KeyCodeMsg::Tab, alt_shift).to_bytes(),
            b"\x1b\x1b[Z".to_vec()
        );
    }

    #[test]
    fn encodes_alt_and_shifted_characters() {
        let alt = KeyEventMsg::new(
            KeyCodeMsg::Char('b'),
            KeyModifiers {
                control: false,
                alt: true,
                shift: false,
            },
        );
        assert_eq!(alt.to_bytes(), b"\x1bb".to_vec());
        let shifted = KeyEventMsg::new(
            KeyCodeMsg::Tab,
            KeyModifiers {
                control: false,
                alt: false,
                shift: true,
            },
        );
        assert_eq!(shifted.to_bytes(), b"\x1b[Z".to_vec());
    }

    #[test]
    fn encodes_sgr_mouse_reports() {
        let down = MouseEventMsg {
            kind: MouseKind::Down,
            column: 3,
            row: 4,
            button: MouseButton::Left,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(down.sgr(3, 4), "\x1b[<0;3;4M");
        let up = MouseEventMsg {
            kind: MouseKind::Up,
            ..down
        };
        assert_eq!(up.sgr(3, 4), "\x1b[<0;3;4m");
        let drag = MouseEventMsg {
            kind: MouseKind::Drag,
            modifiers: KeyModifiers {
                control: false,
                alt: false,
                shift: true,
            },
            ..down
        };
        assert_eq!(drag.sgr(1, 2), "\x1b[<36;1;2M");
        let scroll = MouseEventMsg {
            kind: MouseKind::ScrollUp,
            button: MouseButton::None,
            ..down
        };
        assert_eq!(scroll.sgr(5, 6), "\x1b[<64;5;6M");
    }

    #[tokio::test]
    async fn messages_round_trip() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let message = ClientMessage::Hello {
            version: PROTOCOL_VERSION,
            rows: 24,
            cols: 80,
        };
        write_message(&mut client, &message).await.unwrap();
        let decoded: ClientMessage = read_message(&mut server).await.unwrap().unwrap();
        assert_eq!(decoded, message);
    }

    #[tokio::test]
    async fn eof_is_none() {
        let (client, mut server) = tokio::io::duplex(64);
        drop(client);
        let decoded: Option<ClientMessage> = read_message(&mut server).await.unwrap();
        assert!(decoded.is_none());
    }

    #[test]
    fn draw_round_trips() {
        let message = ServerMessage::Draw {
            data: "\x1b[2J\x1b[Hhi\x1b[?25l".into(),
        };
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            message
        );
    }
}
