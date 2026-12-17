//! tmux-style terminal output: the daemon owns a virtual screen and each
//! client has its own view of the last frame it received. A draw is either a
//! full repaint (after a connect or resize) or a minimal cell diff, encoded as
//! terminal escape sequences.

use ratatui::buffer::{Buffer, Cell};
use ratatui::style::{Color, Modifier};
use unicode_width::UnicodeWidthStr;

/// Per-client renderer state. The server keeps one of these for each attached
/// terminal, so a new client or a resize never depends on another client's
/// last frame.
#[derive(Debug, Default)]
pub struct Tty {
    previous: Option<Buffer>,
}

impl Tty {
    /// Encodes the difference between the client's last frame and `buffer`.
    /// `force_full` is set when the client terminal itself changed size.
    pub fn draw(
        &mut self,
        buffer: &Buffer,
        cursor: Option<(u16, u16)>,
        force_full: bool,
    ) -> String {
        let full = force_full
            || self
                .previous
                .as_ref()
                .is_none_or(|previous| previous.area != buffer.area);
        let mut out = Ansi::default();
        if full {
            out.out.push_str("\x1b[0m\x1b[2J\x1b[H");
            out.cursor = Some((0, 0));
            for y in 0..buffer.area.height {
                for x in 0..buffer.area.width {
                    let cell = &buffer[(x, y)];
                    if needs_draw(cell) {
                        out.cell(x, y, cell, buffer.area.width);
                    }
                }
            }
        } else if let Some(previous) = self.previous.as_ref() {
            for (x, y, cell) in previous.diff(buffer) {
                out.cell(x, y, cell, buffer.area.width);
            }
        }
        out.finish(cursor);
        self.previous = Some(buffer.clone());
        out.out
    }
}

fn needs_draw(cell: &Cell) -> bool {
    cell.symbol() != " "
        || cell.fg != Color::Reset
        || cell.bg != Color::Reset
        || !supported_modifiers(cell.modifier).is_empty()
}

fn supported_modifiers(modifier: Modifier) -> Modifier {
    modifier
        & (Modifier::BOLD
            | Modifier::DIM
            | Modifier::ITALIC
            | Modifier::UNDERLINED
            | Modifier::REVERSED
            | Modifier::CROSSED_OUT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct StyleKey {
    fg: Color,
    bg: Color,
    modifier: Modifier,
}

impl StyleKey {
    fn from_cell(cell: &Cell) -> Self {
        Self {
            fg: cell.fg,
            bg: cell.bg,
            modifier: supported_modifiers(cell.modifier),
        }
    }
}

#[derive(Default)]
struct Ansi {
    out: String,
    cursor: Option<(u16, u16)>,
    style: StyleKey,
}

impl Ansi {
    fn cell(&mut self, x: u16, y: u16, cell: &Cell, columns: u16) {
        let symbol = if cell.symbol().is_empty() {
            " "
        } else {
            cell.symbol()
        };
        let width = UnicodeWidthStr::width(symbol).max(1) as u16;
        // A projection can clip the second half of a wide glyph. Writing its
        // first half in the last column would wrap and corrupt the next row.
        let symbol = if x.saturating_add(width) > columns {
            " "
        } else {
            symbol
        };
        if self.cursor != Some((x, y)) {
            self.move_to(x, y);
        }
        let style = StyleKey::from_cell(cell);
        if style != self.style {
            self.style = style;
            self.out.push_str("\x1b[0");
            if style.modifier.contains(Modifier::BOLD) {
                self.out.push_str(";1");
            }
            if style.modifier.contains(Modifier::DIM) {
                self.out.push_str(";2");
            }
            if style.modifier.contains(Modifier::ITALIC) {
                self.out.push_str(";3");
            }
            if style.modifier.contains(Modifier::UNDERLINED) {
                self.out.push_str(";4");
            }
            if style.modifier.contains(Modifier::REVERSED) {
                self.out.push_str(";7");
            }
            if style.modifier.contains(Modifier::CROSSED_OUT) {
                self.out.push_str(";9");
            }
            push_color(&mut self.out, style.fg, true);
            push_color(&mut self.out, style.bg, false);
            self.out.push('m');
        }
        self.out.push_str(symbol);
        self.cursor = Some((x.saturating_add(width), y));
    }

    fn move_to(&mut self, x: u16, y: u16) {
        self.out.push_str(&format!(
            "\x1b[{};{}H",
            y.saturating_add(1),
            x.saturating_add(1)
        ));
        self.cursor = Some((x, y));
    }

    fn finish(&mut self, cursor: Option<(u16, u16)>) {
        if self.style != StyleKey::default() {
            self.out.push_str("\x1b[0m");
            self.style = StyleKey::default();
        }
        match cursor {
            Some((x, y)) => {
                self.move_to(x, y);
                self.out.push_str("\x1b[?25h");
            }
            None => self.out.push_str("\x1b[?25l"),
        }
    }
}

fn push_color(out: &mut String, color: Color, foreground: bool) {
    use std::fmt::Write as _;
    match color {
        Color::Reset => {
            let _ = write!(out, ";{}", if foreground { 39 } else { 49 });
        }
        Color::Indexed(index) if index < 8 => {
            let _ = write!(
                out,
                ";{}",
                if foreground { 30 } else { 40 } + u16::from(index)
            );
        }
        Color::Indexed(index) if index < 16 => {
            let _ = write!(
                out,
                ";{}",
                if foreground { 90 } else { 100 } + u16::from(index - 8)
            );
        }
        Color::Indexed(index) => {
            let _ = write!(out, ";{};5;{index}", if foreground { 38 } else { 48 });
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, ";{};2;{r};{g};{b}", if foreground { 38 } else { 48 });
        }
        named => {
            let index = named_index(named);
            let _ = write!(out, ";{};5;{index}", if foreground { 38 } else { 48 });
        }
    }
}

fn named_index(color: Color) -> u8 {
    match color {
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
        _ => 7,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;
    use vt100::Parser;

    fn screen(rows: u16, cols: u16, data: &str) -> Parser {
        let rows = std::num::NonZeroU16::new(rows).expect("non-zero rows");
        let cols = std::num::NonZeroU16::new(cols).expect("non-zero cols");
        let mut parser = Parser::new(rows, cols, 0);
        parser.process(data.as_bytes());
        parser
    }

    #[test]
    fn full_draw_clears_and_places_text() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 5));
        buffer.set_string(2, 1, "hello", Style::default().fg(Color::Rgb(1, 2, 3)));
        let data = Tty::default().draw(&buffer, Some((3, 2)), true);
        let parser = screen(5, 20, &data);
        let text = parser.screen().contents();
        assert_eq!(text.lines().nth(1), Some("  hello"));
        assert_eq!(parser.screen().cursor_position(), (2, 3));
    }

    #[test]
    fn diff_draw_only_sends_changes() {
        let mut tty = Tty::default();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 5));
        buffer.set_string(0, 0, "abc", Style::default());
        let first = tty.draw(&buffer, None, true);
        let mut parser = screen(5, 20, &first);

        buffer.set_string(1, 0, "X", Style::default());
        let second = tty.draw(&buffer, None, false);
        assert!(!second.contains("\x1b[2J"));
        parser.process(second.as_bytes());
        let text = parser.screen().contents();
        assert_eq!(text.lines().next(), Some("aXc"));
    }

    #[test]
    fn area_change_forces_a_clear() {
        let mut tty = Tty::default();
        let first = tty.draw(&Buffer::empty(Rect::new(0, 0, 20, 5)), None, false);
        assert!(first.contains("\x1b[2J"));
        let second = tty.draw(&Buffer::empty(Rect::new(0, 0, 10, 3)), None, false);
        assert!(second.contains("\x1b[2J"));
    }

    #[test]
    fn clipped_wide_glyphs_do_not_wrap() {
        for force_full in [true, false] {
            let mut tty = Tty::default();
            let mut initial = Buffer::empty(Rect::new(0, 0, 4, 2));
            initial.set_string(0, 1, "keep", Style::default());
            let first = tty.draw(&initial, None, true);
            let mut parser = screen(2, 4, &first);

            let mut buffer = initial.clone();
            buffer.set_string(3, 0, "界", Style::default());
            let data = tty.draw(&buffer, None, force_full);
            parser.process(data.as_bytes());
            assert_eq!(parser.screen().contents().lines().nth(1), Some("keep"));
        }
    }

    #[test]
    fn styled_blank_cells_are_drawn() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        buffer[(1, 0)].set_symbol(" ").set_bg(Color::Blue);
        let data = Tty::default().draw(&buffer, None, true);
        assert!(data.contains("44m") || data.contains(";5;4m"));
    }
}
