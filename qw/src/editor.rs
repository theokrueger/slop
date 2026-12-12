use unicode_width::UnicodeWidthChar;

pub const PROMPT_PREFIX: &str = "> ";
pub const CONTINUATION_PREFIX: &str = "  ";

/// A small, byte-indexed text editor. Cursor positions always fall on UTF-8
/// character boundaries; wrapping is visual and does not modify the text.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Editor {
    text: String,
    cursor: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedText {
    pub lines: Vec<String>,
    pub cursor_row: usize,
    pub cursor_column: usize,
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set_text(&mut self, text: &str) {
        self.text.clear();
        self.cursor = 0;
        self.insert_str(text);
    }

    pub fn insert(&mut self, character: char) {
        self.text.insert(self.cursor, character);
        self.cursor += character.len_utf8();
    }

    pub fn insert_str(&mut self, text: &str) {
        let normalized = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ");
        let normalized: String = normalized
            .chars()
            .filter(|character| !character.is_control() || *character == '\n')
            .collect();
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
    }

    pub fn newline(&mut self) {
        self.insert('\n');
    }

    pub fn backspace_word(&mut self) {
        let start = self.previous_word_boundary();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub fn backspace(&mut self) {
        if let Some(previous) = self.previous_boundary(self.cursor) {
            self.text.replace_range(previous..self.cursor, "");
            self.cursor = previous;
        }
    }

    pub fn delete(&mut self) {
        if let Some(next) = self.next_boundary(self.cursor) {
            self.text.replace_range(self.cursor..next, "");
        }
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn move_word_left(&mut self) {
        self.cursor = self.previous_word_boundary();
    }

    pub fn move_word_right(&mut self) {
        self.cursor = self.next_word_boundary();
    }

    pub fn move_left(&mut self) {
        if let Some(previous) = self.previous_boundary(self.cursor) {
            self.cursor = previous;
        }
    }

    pub fn move_right(&mut self) {
        if let Some(next) = self.next_boundary(self.cursor) {
            self.cursor = next;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = self.line_start(self.cursor);
    }

    pub fn move_end(&mut self) {
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |offset| self.cursor + offset);
    }

    pub fn move_up(&mut self) {
        let start = self.line_start(self.cursor);
        if start == 0 {
            self.cursor = 0;
            return;
        }

        let column = self.text[start..self.cursor].chars().count();
        let previous_end = start - 1;
        let previous_start = self.line_start(previous_end);
        self.cursor = byte_at_column(
            &self.text[previous_start..previous_end],
            previous_start,
            column,
        );
    }

    pub fn move_down(&mut self) {
        let start = self.line_start(self.cursor);
        let column = self.text[start..self.cursor].chars().count();
        let Some(next_line_offset) = self.text[start..].find('\n') else {
            self.cursor = self.text.len();
            return;
        };

        let next_start = start + next_line_offset + 1;
        let next_end = self.text[next_start..]
            .find('\n')
            .map_or(self.text.len(), |offset| next_start + offset);
        self.cursor = byte_at_column(&self.text[next_start..next_end], next_start, column);
    }

    /// Wrap at display-cell boundaries. A two-cell character never straddles
    /// rows, and the returned cursor is measured in terminal cells.
    pub fn wrapped(&self, width: usize) -> WrappedText {
        let width = width.max(1);
        let mut lines = vec![String::new()];
        let mut row = 0;
        let mut column = 0;
        let mut cursor = None;

        for (index, character) in self.text.char_indices() {
            if character == '\n' {
                if self.cursor == index {
                    cursor = Some((row, column.min(width.saturating_sub(1))));
                }
                lines.push(String::new());
                row += 1;
                column = 0;
                continue;
            }

            let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if column > 0 && column + character_width > width {
                lines.push(String::new());
                row += 1;
                column = 0;
            }
            if self.cursor == index {
                cursor = Some((row, column));
            }
            lines[row].push(character);
            column += character_width;
        }

        if self.cursor == self.text.len() {
            if column >= width {
                lines.push(String::new());
                row += 1;
                column = 0;
            }
            cursor = Some((row, column));
        }

        let (cursor_row, cursor_column) = cursor.unwrap_or((0, 0));
        WrappedText {
            lines,
            cursor_row,
            cursor_column,
        }
    }

    fn previous_word_boundary(&self) -> usize {
        let mut cursor = self.cursor;
        while let Some(previous) = self.previous_boundary(cursor) {
            if !self.text[previous..cursor]
                .chars()
                .next()
                .unwrap()
                .is_whitespace()
            {
                break;
            }
            cursor = previous;
        }
        while let Some(previous) = self.previous_boundary(cursor) {
            if self.text[previous..cursor]
                .chars()
                .next()
                .unwrap()
                .is_whitespace()
            {
                break;
            }
            cursor = previous;
        }
        cursor
    }

    fn next_word_boundary(&self) -> usize {
        let mut cursor = self.cursor;
        while let Some(next) = self.next_boundary(cursor) {
            if self.text[cursor..next]
                .chars()
                .next()
                .unwrap()
                .is_whitespace()
            {
                break;
            }
            cursor = next;
        }
        while let Some(next) = self.next_boundary(cursor) {
            if !self.text[cursor..next]
                .chars()
                .next()
                .unwrap()
                .is_whitespace()
            {
                break;
            }
            cursor = next;
        }
        cursor
    }

    fn previous_boundary(&self, cursor: usize) -> Option<usize> {
        self.text[..cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
    }

    fn next_boundary(&self, cursor: usize) -> Option<usize> {
        self.text[cursor..]
            .char_indices()
            .nth(1)
            .map(|(index, _)| cursor + index)
            .or((cursor < self.text.len()).then_some(self.text.len()))
    }

    fn line_start(&self, cursor: usize) -> usize {
        self.text[..cursor].rfind('\n').map_or(0, |index| index + 1)
    }
}

fn byte_at_column(line: &str, line_start: usize, column: usize) -> usize {
    line.char_indices()
        .nth(column)
        .map_or(line_start + line.len(), |(index, _)| line_start + index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(text: &str, cursor: usize) -> Editor {
        Editor {
            text: text.to_owned(),
            cursor,
        }
    }

    #[test]
    fn wraps_and_tracks_cursor_without_changing_text() {
        let wrapped = editor("abcdef", 6).wrapped(3);
        assert_eq!(wrapped.lines, ["abc", "def", ""]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_column), (2, 0));

        let wrapped = editor("abcdef", 3).wrapped(3);
        assert_eq!(wrapped.lines, ["abc", "def"]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_column), (1, 0));
    }

    #[test]
    fn explicit_newlines_create_visual_rows() {
        let wrapped = editor("one\ntwo", 4).wrapped(20);
        assert_eq!(wrapped.lines, ["one", "two"]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_column), (1, 0));
    }

    #[test]
    fn wide_characters_wrap_as_a_unit() {
        let wrapped = editor("a界b", 1).wrapped(3);
        assert_eq!(wrapped.lines, ["a界", "b"]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_column), (0, 1));
    }

    #[test]
    fn edits_at_utf8_boundaries() {
        let mut input = editor("a🦀b", 1);
        input.backspace();
        assert_eq!(input.text(), "🦀b");
        input.move_right();
        input.delete();
        assert_eq!(input.text(), "🦀");
        input.insert('c');
        assert_eq!(input.text(), "🦀c");
    }

    #[test]
    fn word_navigation_and_deletion_cross_whitespace() {
        let mut input = editor("one two  three", 8);
        input.move_word_left();
        assert_eq!(input.cursor, 4);
        input.move_word_left();
        assert_eq!(input.cursor, 0);
        input.move_word_right();
        assert_eq!(input.cursor, 4);
        input.move_word_right();
        assert_eq!(input.cursor, 9);
        input.move_word_right();
        assert_eq!(input.cursor, 14);
        input.backspace_word();
        assert_eq!(input.text(), "one two  ");
        input.backspace_word();
        assert_eq!(input.text(), "one ");
    }

    #[test]
    fn vertical_navigation_preserves_character_column() {
        let mut input = editor("first\nshort\nlast", 9);
        assert_eq!(input.text(), "first\nshort\nlast");
        input.move_up();
        assert_eq!(input.cursor, 3);
        input.move_down();
        assert_eq!(input.cursor, 9);
        input.move_end();
        assert_eq!(input.cursor, 11);
        input.move_down();
        assert_eq!(input.cursor, 16);
    }

    #[test]
    fn paste_normalizes_line_endings_and_filters_controls() {
        let mut input = Editor::default();
        input.insert_str("a\r\nb\rc\td\u{7}");
        assert_eq!(input.text(), "a\nb\nc    d");
    }
}
