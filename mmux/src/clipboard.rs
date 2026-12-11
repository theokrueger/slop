//! OSC 52 clipboard payloads.
//!
//! Terminals exchange clipboard text as base64 in an OSC 52 escape sequence.
//! mmux both emits those sequences for its own selections and decodes the ones
//! pane programs write, which is how copying can reach a terminal on the other
//! end of an SSH connection.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes bytes with the standard alphabet and padding.
pub fn encode(bytes: &[u8]) -> String {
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

/// Decodes standard base64, with or without padding. Returns `None` for an
/// invalid payload rather than silently pasting something the program did not
/// copy.
pub fn decode(encoded: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(encoded.len() / 4 * 3);
    let mut bits = 0u32;
    let mut accumulator = 0u32;
    let mut symbols = 0usize;
    let mut padding = 0usize;
    for &symbol in encoded.as_bytes() {
        if symbol == b'=' {
            padding += 1;
            continue;
        }
        if padding > 0 {
            return None;
        }
        let value = match symbol {
            b'A'..=b'Z' => symbol - b'A',
            b'a'..=b'z' => symbol - b'a' + 26,
            b'0'..=b'9' => symbol - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        symbols += 1;
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((accumulator >> bits) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    let expected = match symbols % 4 {
        0 => 0,
        2 => 2,
        3 => 1,
        _ => return None,
    };
    if padding > 2 || (padding != 0 && padding != expected) || bits >= 6 || accumulator != 0 {
        return None;
    }
    Some(bytes)
}

/// The OSC 52 sequence that puts `text` on the system clipboard.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", encode(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_with_padding() {
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"a"), "YQ==");
        assert_eq!(encode(b"ab"), "YWI=");
        assert_eq!(encode(b"abc"), "YWJj");
        assert_eq!(encode(b"hello\nworld"), "aGVsbG8Kd29ybGQ=");
    }

    #[test]
    fn decodes_what_it_encodes() {
        for text in ["", "a", "ab", "abc", "hello\nworld", "unicode: \u{1f980}"] {
            assert_eq!(
                decode(&encode(text.as_bytes())).as_deref(),
                Some(text.as_bytes()),
                "{text:?}"
            );
        }
        // Unpadded payloads are common enough to accept.
        assert_eq!(decode("YQ").as_deref(), Some(b"a".as_slice()));
    }

    #[test]
    fn rejects_malformed_payloads() {
        assert!(decode("Y").is_none());
        assert!(decode("YQ=").is_none());
        assert!(decode("Y=Q=").is_none());
        assert!(decode("YWJ$").is_none());
    }

    #[test]
    fn frames_an_osc_52_clipboard_write() {
        assert_eq!(osc52("hello"), "\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(osc52(""), "\x1b]52;c;\x07");
    }
}
