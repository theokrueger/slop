//! Minimal parser for Valve's text KeyValues format (VDF / ACF).
//!
//! Only what is needed to read `steamapps/libraryfolders.vdf` and
//! `appmanifest_*.acf`.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Vdf {
    Str(String),
    Block(BTreeMap<String, Vdf>),
}

impl Vdf {
    pub fn get(&self, key: &str) -> Option<&Vdf> {
        match self {
            Vdf::Block(map) => map.get(key),
            Vdf::Str(_) => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Vdf::Str(s) => Some(s),
            Vdf::Block(_) => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_str()?.trim().parse().ok()
    }

    pub fn entries(&self) -> Option<&BTreeMap<String, Vdf>> {
        match self {
            Vdf::Block(map) => Some(map),
            Vdf::Str(_) => None,
        }
    }
}

/// Parse a VDF document. Never fails: malformed input simply ends the block.
pub fn parse(text: &str) -> Vdf {
    let mut parser = Parser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    Vdf::Block(parser.block())
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn skip_whitespace_and_comments(&mut self) {
        loop {
            while self.pos < self.bytes.len()
                && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
            {
                self.pos += 1;
            }
            let is_comment = self.pos + 1 < self.bytes.len()
                && self.bytes[self.pos] == b'/'
                && self.bytes[self.pos + 1] == b'/';
            if is_comment {
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                return;
            }
        }
    }

    fn read_token(&mut self) -> Option<String> {
        self.skip_whitespace_and_comments();
        if self.pos >= self.bytes.len() {
            return None;
        }

        if self.bytes[self.pos] == b'"' {
            self.pos += 1;
            let mut out = Vec::new();
            while self.pos < self.bytes.len() && self.bytes[self.pos] != b'"' {
                if self.bytes[self.pos] == b'\\' && self.pos + 1 < self.bytes.len() {
                    let escaped = self.bytes[self.pos + 1];
                    out.push(match escaped {
                        b'n' => b'\n',
                        b't' => b'\t',
                        other => other,
                    });
                    self.pos += 2;
                } else {
                    out.push(self.bytes[self.pos]);
                    self.pos += 1;
                }
            }
            if self.pos < self.bytes.len() {
                self.pos += 1; // closing quote
            }
            return Some(String::from_utf8_lossy(&out).into_owned());
        }

        let start = self.pos;
        while self.pos < self.bytes.len()
            && !matches!(
                self.bytes[self.pos],
                b' ' | b'\t' | b'\r' | b'\n' | b'{' | b'}' | b'"'
            )
        {
            self.pos += 1;
        }
        if start == self.pos {
            return None;
        }
        Some(String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned())
    }

    fn block(&mut self) -> BTreeMap<String, Vdf> {
        let mut map = BTreeMap::new();
        loop {
            self.skip_whitespace_and_comments();
            if self.pos >= self.bytes.len() {
                break;
            }
            if self.bytes[self.pos] == b'}' {
                self.pos += 1;
                break;
            }

            let Some(key) = self.read_token() else { break };
            if key.is_empty() {
                self.pos += 1;
                continue;
            }

            self.skip_whitespace_and_comments();
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b'{' {
                self.pos += 1;
                let inner = self.block();
                map.insert(key, Vdf::Block(inner));
            } else {
                match self.read_token() {
                    Some(value) => {
                        map.insert(key, Vdf::Str(value));
                    }
                    None => break,
                }
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_blocks_strings_and_comments() {
        let text = r#"// a comment
"AppState"
{
	"appid"		"440"
	"name"		"Team \"Fortress\" 2"
	"InstalledDepots"
	{
		"441" { "size" "123" }   // inline comment
	}
	"unquoted"	value
}"#;
        let parsed = parse(text);
        let state = parsed.get("AppState").expect("AppState block");
        assert_eq!(state.get("appid").and_then(Vdf::as_str), Some("440"));
        assert_eq!(
            state.get("name").and_then(Vdf::as_str),
            Some("Team \"Fortress\" 2")
        );
        assert_eq!(
            state
                .get("InstalledDepots")
                .and_then(|d| d.get("441"))
                .and_then(|d| d.get("size"))
                .and_then(Vdf::as_u64),
            Some(123)
        );
        assert_eq!(state.get("unquoted").and_then(Vdf::as_str), Some("value"));
    }

    #[test]
    fn parses_library_folders() {
        let text = r#""libraryfolders"
{
	"0"
	{
		"path"		"/home/me/.local/share/Steam"
		"apps"
		{
			"440"		"12345"
		}
	}
}"#;
        let parsed = parse(text);
        let folders = parsed.get("libraryfolders").and_then(Vdf::entries).unwrap();
        let zero = folders.get("0").unwrap();
        assert_eq!(
            zero.get("path").and_then(Vdf::as_str),
            Some("/home/me/.local/share/Steam")
        );
        assert_eq!(
            zero.get("apps")
                .and_then(|a| a.get("440"))
                .and_then(Vdf::as_str),
            Some("12345")
        );
    }

    #[test]
    fn malformed_input_does_not_panic() {
        let _ = parse("");
        let _ = parse("{{{{");
        let _ = parse("\"unterminated");
        let _ = parse("\"a\" \"b");
    }
}
