use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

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
    /// Logical (newline-delimited) line index for each rendered row.
    pub row_logical: Vec<usize>,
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

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replace the text between `start` and the cursor, leaving the cursor at
    /// the end of the replacement.
    pub fn replace_before_cursor(&mut self, start: usize, replacement: &str) {
        self.text.replace_range(start..self.cursor, replacement);
        self.cursor = start + replacement.len();
    }

    pub fn set_cursor(&mut self, cursor: usize) {
        self.cursor = cursor.min(self.text.len());
        while !self.text.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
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

    pub fn delete_current_line(&mut self) {
        if self.text.is_empty() {
            return;
        }

        let start = self.line_start(self.cursor);
        let end = self.text[start..]
            .find('\n')
            .map_or(self.text.len(), |offset| start + offset);
        if end < self.text.len() {
            self.text.replace_range(start..=end, "");
            self.cursor = start;
        } else if start > 0 {
            self.text.replace_range(start - 1..end, "");
            self.cursor = start - 1;
        } else {
            self.clear();
        }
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

        let column = self.text[start..self.cursor].width();
        let previous_end = start - 1;
        let previous_start = self.line_start(previous_end);
        self.cursor = byte_at_display_column(
            &self.text[previous_start..previous_end],
            previous_start,
            column,
        );
    }

    pub fn move_down(&mut self) {
        let start = self.line_start(self.cursor);
        let column = self.text[start..self.cursor].width();
        let Some(next_line_offset) = self.text[start..].find('\n') else {
            self.cursor = self.text.len();
            return;
        };

        let next_start = start + next_line_offset + 1;
        let next_end = self.text[next_start..]
            .find('\n')
            .map_or(self.text.len(), |offset| next_start + offset);
        self.cursor = byte_at_display_column(&self.text[next_start..next_end], next_start, column);
    }

    /// Wrap at display-cell boundaries. A two-cell character never straddles
    /// rows, and the returned cursor is measured in terminal cells. A grapheme
    /// wider than `width` stays intact on its own overfull row so that wrapping
    /// never splits a grapheme or loses synchronization with the source text.
    pub fn wrapped(&self, width: usize) -> WrappedText {
        let width = width.max(1);
        let mut lines = vec![String::new()];
        let mut row_logical = vec![0usize];
        let mut logical = 0;
        let mut row = 0;
        let mut column = 0;
        let mut cursor = None;

        for (index, grapheme) in self.text.grapheme_indices(true) {
            if grapheme == "\n" {
                if self.cursor == index {
                    cursor = Some((row, column.min(width.saturating_sub(1))));
                }
                lines.push(String::new());
                logical += 1;
                row_logical.push(logical);
                row += 1;
                column = 0;
                continue;
            }

            let character_width = UnicodeWidthStr::width(grapheme);
            if column > 0 && column + character_width > width {
                lines.push(String::new());
                row_logical.push(logical);
                row += 1;
                column = 0;
            }
            if self.cursor == index {
                cursor = Some((row, column));
            }
            lines[row].push_str(grapheme);
            column += character_width;
        }

        if self.cursor == self.text.len() {
            if column >= width {
                lines.push(String::new());
                row_logical.push(logical);
                row += 1;
                column = 0;
            }
            cursor = Some((row, column));
        }

        let (cursor_row, cursor_column) = cursor.unwrap_or((0, 0));
        WrappedText {
            lines,
            row_logical,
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
            .grapheme_indices(true)
            .next_back()
            .map(|(index, _)| index)
    }

    fn next_boundary(&self, cursor: usize) -> Option<usize> {
        self.text[cursor..]
            .grapheme_indices(true)
            .nth(1)
            .map(|(index, _)| cursor + index)
            .or((cursor < self.text.len()).then_some(self.text.len()))
    }

    fn line_start(&self, cursor: usize) -> usize {
        self.text[..cursor].rfind('\n').map_or(0, |index| index + 1)
    }
}

fn byte_at_display_column(line: &str, line_start: usize, column: usize) -> usize {
    let mut current_column = 0;
    for (index, grapheme) in line.grapheme_indices(true) {
        let width = grapheme.width();
        // A cursor cannot occupy the middle of a wide grapheme, so snap to
        // its leading edge when the requested display column falls inside it.
        if column < current_column + width {
            return line_start + index;
        }
        current_column += width;
    }
    line_start + line.len()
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
        assert_eq!(wrapped.row_logical, [0, 1]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_column), (1, 0));

        let wrapped = editor("abcdefghi\njk", 11).wrapped(8);
        assert_eq!(wrapped.lines, ["abcdefgh", "i", "jk"]);
        assert_eq!(wrapped.row_logical, [0, 0, 1]);
    }

    #[test]
    fn wide_characters_wrap_as_a_unit() {
        let wrapped = editor("a界b", 1).wrapped(3);
        assert_eq!(wrapped.lines, ["a界", "b"]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_column), (0, 1));
    }

    #[test]
    fn overwide_graphemes_stay_intact_on_an_overfull_row() {
        let wrapped = editor("a界b", 4).wrapped(1);
        assert_eq!(wrapped.lines, ["a", "界", "b"]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_column), (2, 0));

        let wrapped = editor("界", 3).wrapped(1);
        assert_eq!(wrapped.lines, ["界", ""]);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_column), (1, 0));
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
    fn deletes_the_current_logical_line_and_its_separator() {
        let mut input = editor("one\ntwo\nthree", 5);
        input.delete_current_line();
        assert_eq!(input.text(), "one\nthree");
        assert_eq!(input.cursor, 4);

        input.delete_current_line();
        assert_eq!(input.text(), "one");
        assert_eq!(input.cursor, 3);

        input.delete_current_line();
        assert!(input.text().is_empty());
        assert_eq!(input.cursor, 0);

        input.insert_str("first\nsecond");
        input.move_home();
        input.move_up();
        input.delete_current_line();
        assert_eq!(input.text(), "second");
        assert_eq!(input.cursor, 0);
    }

    #[test]
    fn editing_does_not_split_grapheme_clusters() {
        let mut input = Editor::default();
        input.insert_str("e\u{301}👨‍👩‍👧‍👦x");
        input.backspace();
        assert_eq!(input.text(), "e\u{301}👨‍👩‍👧‍👦");
        input.backspace();
        assert_eq!(input.text(), "e\u{301}");
        input.backspace();
        assert_eq!(input.text(), "");

        input.insert_str("e\u{301}x");
        let wrapped = input.wrapped(1);
        assert_eq!(wrapped.lines, ["e\u{301}", "x", ""]);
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
    fn vertical_navigation_uses_display_cells_and_snaps_inside_wide_graphemes() {
        let mut input = editor("界x\nab", 3);
        input.move_down();
        assert_eq!(input.cursor, 7);
        input.move_up();
        assert_eq!(input.cursor, 3);

        let mut input = editor("界\nx", 5);
        input.move_up();
        assert_eq!(input.cursor, 0);
        input.move_down();
        assert_eq!(input.cursor, 4);
    }

    #[test]
    fn paste_normalizes_line_endings_and_filters_controls() {
        let mut input = Editor::default();
        input.insert_str("a\r\nb\rc\td\u{7}");
        assert_eq!(input.text(), "a\nb\nc    d");
    }
}
