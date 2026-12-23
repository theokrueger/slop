use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;

pub fn markdown_lines(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    markdown_lines_with_breaks(text, theme, false)
}

pub fn user_markdown_lines(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    markdown_lines_with_breaks(text, theme, true)
}

fn markdown_lines_with_breaks(
    text: &str,
    theme: &Theme,
    preserve_softbreaks: bool,
) -> Vec<Line<'static>> {
    let mut renderer = Renderer::new(theme, preserve_softbreaks);
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH);
    for event in Parser::new_ext(text, options) {
        renderer.event(event);
    }
    renderer.finish()
}

struct Renderer<'a> {
    theme: &'a Theme,
    output: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    style: Style,
    style_stack: Vec<Style>,
    prefix: String,
    continuation_prefix: String,
    prefix_style: Style,
    list_stack: Vec<Option<u64>>,
    quote_depth: usize,
    code: Option<(String, String)>,
    code_fenced: bool,
    preserve_softbreaks: bool,
    table: Option<Table>,
}

impl<'a> Renderer<'a> {
    fn new(theme: &'a Theme, preserve_softbreaks: bool) -> Self {
        Self {
            theme,
            output: Vec::new(),
            spans: Vec::new(),
            style: Style::default(),
            style_stack: Vec::new(),
            prefix: String::new(),
            continuation_prefix: String::new(),
            prefix_style: Style::default(),
            list_stack: Vec::new(),
            quote_depth: 0,
            code: None,
            code_fenced: false,
            preserve_softbreaks,
            table: None,
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                if let Some((_, body)) = &mut self.code {
                    body.push_str(&text);
                } else {
                    self.text(&text);
                }
            }
            Event::Code(code) => {
                let markdown = self.theme.syntax.colors_for(["markdown"]);
                let style = self.style.fg(markdown.string.to_ratatui());
                self.span(code, style);
            }
            Event::InlineHtml(html) | Event::Html(html) => self.text(&html),
            Event::SoftBreak => {
                if self.preserve_softbreaks {
                    self.finish_line();
                } else {
                    self.span(" ", self.style);
                }
            }
            Event::HardBreak => self.finish_line(),
            Event::Rule => {
                self.finish_line();
                self.output.push(Line::from(Span::styled(
                    "----------------------------------------",
                    Style::default().fg(self.theme.fg_light),
                )));
                self.blank();
            }
            Event::FootnoteReference(reference) => self.span(format!("[^{reference}]"), self.style),
            Event::TaskListMarker(checked) => {
                let marker = if checked { "[x] " } else { "[ ] " };
                self.prefix.push_str(marker);
                self.continuation_prefix.push_str(marker);
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.list_stack.is_empty() {
                    self.blank();
                } else if !self.spans.is_empty() {
                    // A loose list starts a paragraph immediately after its
                    // item marker. Keep that marker for the first text line.
                    self.finish_line();
                }
            }
            Tag::Table(alignments) => {
                self.finish_line();
                self.table = Some(Table::new(alignments));
            }
            Tag::TableHead => {
                if let Some(table) = &mut self.table {
                    table.start_row(true);
                }
            }
            Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.start_row(false);
                }
            }
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.current_cell.clear();
                }
            }
            Tag::Heading { level, .. } => {
                self.blank();
                let mut style = Style::default()
                    .fg(self.theme.accent)
                    .add_modifier(Modifier::BOLD);
                if level == HeadingLevel::H1 {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                self.push_style(style);
                let hashes = if matches!(level, HeadingLevel::H1 | HeadingLevel::H2) {
                    String::new()
                } else {
                    format!("{} ", "#".repeat(level as usize))
                };
                self.prefix = format!("{}{}", self.quote_prefix(), hashes);
                self.prefix_style = self.style;
            }
            Tag::CodeBlock(kind) => {
                self.finish_line();
                let (language, fenced) = match kind {
                    CodeBlockKind::Fenced(language) => (language.to_string(), true),
                    CodeBlockKind::Indented => (String::new(), false),
                };
                self.code = Some((language, String::new()));
                self.code_fenced = fenced;
                if fenced {
                    self.output.push(Line::from(Span::styled(
                        format!("```{}", self.code.as_ref().unwrap().0),
                        Style::default().fg(self.theme.fg_light),
                    )));
                }
            }
            Tag::List(start) => {
                self.finish_line();
                self.list_stack.push(start);
            }
            Tag::Item => {
                self.finish_line();
                let depth = self.list_stack.len().saturating_sub(1);
                let marker = match self.list_stack.last_mut() {
                    Some(Some(start)) => {
                        let current = *start;
                        *start += 1;
                        format!("{current}. ")
                    }
                    _ => "- ".to_owned(),
                };
                let quote = self.quote_prefix();
                let indent = "  ".repeat(depth);
                self.prefix = format!("{quote}{indent}{marker}");
                self.continuation_prefix = format!("{quote}{indent}{}", " ".repeat(marker.width()));
                self.prefix_style = Style::default().fg(self.theme.accent);
            }
            Tag::BlockQuote(_) => {
                self.finish_line();
                self.quote_depth += 1;
                self.push_style(
                    Style::default()
                        .fg(self.theme.fg_light)
                        .add_modifier(Modifier::ITALIC),
                );
                self.prefix = self.quote_prefix();
                self.continuation_prefix = self.prefix.clone();
                self.prefix_style = self.style;
            }
            Tag::Strong => self.push_style(self.style.add_modifier(Modifier::BOLD)),
            Tag::Emphasis => self.push_style(self.style.add_modifier(Modifier::ITALIC)),
            Tag::Strikethrough => {
                self.push_style(self.style.add_modifier(Modifier::CROSSED_OUT));
            }
            Tag::Link { .. } | Tag::Image { .. } => {
                let style = self.style.fg(self.theme.accent);
                self.push_style(style.add_modifier(Modifier::UNDERLINED));
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    table.finish_cell();
                }
            }
            TagEnd::TableRow | TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.finish_row();
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.output.extend(table.render());
                }
                self.blank();
            }
            TagEnd::Paragraph => self.finish_line(),
            TagEnd::Heading(_) => {
                self.finish_line();
                self.pop_style();
                self.blank();
            }
            TagEnd::CodeBlock => self.finish_code(),
            TagEnd::List(_) => {
                self.finish_line();
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.blank();
                }
            }
            TagEnd::Item => {
                self.finish_line();
                self.prefix = self.quote_prefix();
                self.continuation_prefix = self.prefix.clone();
                self.prefix_style = self.style;
            }
            TagEnd::BlockQuote(_) => {
                self.finish_line();
                self.pop_style();
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.prefix = self.quote_prefix();
                self.continuation_prefix = self.prefix.clone();
                self.prefix_style = self.style;
                if self.quote_depth == 0 {
                    self.blank();
                }
            }
            TagEnd::Strong
            | TagEnd::Emphasis
            | TagEnd::Strikethrough
            | TagEnd::Link
            | TagEnd::Image => self.pop_style(),
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            self.span(part, self.style);
            if parts.peek().is_some() {
                self.finish_line();
            }
        }
    }

    fn span(&mut self, text: impl Into<String>, style: Style) {
        let text = text.into();
        if !text.is_empty() {
            if let Some(table) = &mut self.table {
                table.current_cell.push(Span::styled(text, style));
            } else {
                self.spans.push(Span::styled(text, style));
            }
        }
    }

    fn finish_line(&mut self) {
        if self.table.is_some()
            || (self.spans.is_empty() && self.prefix == self.continuation_prefix)
        {
            // A structural flush is not a new line of quote content.
            return;
        }
        let prefix = std::mem::take(&mut self.prefix);
        let mut spans = Vec::new();
        if !prefix.is_empty() {
            spans.push(Span::styled(prefix, self.prefix_style));
        }
        spans.append(&mut self.spans);
        if spans.iter().any(|span| !span.content.trim().is_empty()) {
            self.output.push(Line::from(spans));
        }
        self.prefix.clone_from(&self.continuation_prefix);
    }

    fn blank(&mut self) {
        self.finish_line();
        if self.output.last().is_some_and(|line| {
            line.spans
                .iter()
                .any(|span| !span.content.trim().is_empty())
        }) {
            self.output.push(Line::default());
        }
    }

    fn finish_code(&mut self) {
        let Some((language, body)) = self.code.take() else {
            return;
        };
        // Fenced info strings may include attributes after the language.
        let language = language.split_whitespace().next().unwrap_or_default();
        if language.eq_ignore_ascii_case("mermaid") {
            if let Some(lines) = super::mermaid::render(&body, self.theme) {
                self.output.extend(lines);
            } else {
                self.output.extend(body.lines().map(|line| {
                    Line::from(Span::styled(
                        line.to_owned(),
                        Style::default().fg(self.theme.fg_light),
                    ))
                }));
            }
        } else {
            self.output
                .extend(super::highlight_code(language, &body, self.theme));
        }
        if self.code_fenced {
            self.output.push(Line::from(Span::styled(
                "```",
                Style::default().fg(self.theme.fg_light),
            )));
        }
        self.code_fenced = false;
        self.blank();
    }

    fn push_style(&mut self, style: Style) {
        self.style_stack.push(self.style);
        self.style = style;
    }

    fn pop_style(&mut self) {
        self.style = self.style_stack.pop().unwrap_or_default();
    }

    fn quote_prefix(&self) -> String {
        "| ".repeat(self.quote_depth)
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.finish_code();
        self.finish_line();
        self.output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn render(text: &str) -> (Theme, Vec<Line<'static>>) {
        let theme = Theme::from(&crate::config::Config::default());
        let lines = markdown_lines(text, &theme);
        (theme, lines)
    }

    #[test]
    fn markdown_constructs_use_qw_style_presentation() {
        let (theme, lines) = render(
            "# Title\n\n**bold** *italic* `code` [link](https://example.com)\n\n- one\n- two\n\n> quote\n\n---",
        );
        let title = lines.iter().find(|line| text(line) == "Title").unwrap();
        assert!(title.spans.iter().any(|span| {
            span.style
                .add_modifier
                .contains(Modifier::BOLD | Modifier::UNDERLINED)
        }));

        let inline = lines
            .iter()
            .find(|line| text(line).contains("bold italic code link"))
            .unwrap();
        assert!(inline.spans.iter().any(|span| {
            span.content == "bold" && span.style.add_modifier.contains(Modifier::BOLD)
        }));
        assert!(inline.spans.iter().any(|span| {
            span.content == "italic" && span.style.add_modifier.contains(Modifier::ITALIC)
        }));
        assert!(inline.spans.iter().any(|span| span.content == "code"
            && span.style.fg == Some(theme.syntax.default.string.to_ratatui())));
        assert!(inline.spans.iter().any(|span| {
            span.content == "link" && span.style.add_modifier.contains(Modifier::UNDERLINED)
        }));

        assert!(lines.iter().any(|line| text(line).starts_with("- one")));
        assert!(lines.iter().any(|line| text(line).starts_with("- two")));
        let quote = lines
            .iter()
            .find(|line| text(line).starts_with("| quote"))
            .unwrap();
        assert!(quote.spans.iter().any(|span| {
            span.content == "quote" && span.style.add_modifier.contains(Modifier::ITALIC)
        }));
        assert!(lines.iter().any(|line| text(line).contains("-----")));
    }

    #[test]
    fn quote_and_loose_list_prefixes_stay_on_the_content_line() {
        let (_, lines) = render("> quote");
        assert_eq!(lines.iter().map(text).collect::<Vec<_>>(), ["| quote", ""]);
        let (_, lines) = render("1. one\n\n2. two");
        assert_eq!(
            lines.iter().map(text).collect::<Vec<_>>(),
            ["1. one", "2. two", ""]
        );
    }

    #[test]
    fn quoted_lists_keep_the_quote_on_continuation_lines() {
        let (_, lines) = render("> - first  \n>   second\n> - third");
        assert_eq!(
            lines.iter().map(text).collect::<Vec<_>>(),
            ["| - first", "|   second", "| - third", ""]
        );
    }

    #[test]
    fn strikethrough_is_limited_to_marked_text() {
        let (_, lines) = render("~~old~~ new");
        assert_eq!(text(&lines[0]), "old new");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::CROSSED_OUT)
        );
        assert!(
            !lines[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::CROSSED_OUT)
        );
    }

    #[test]
    fn header_only_table_keeps_its_separator() {
        let (_, lines) = render("| Name |\n|:-----|");
        assert_eq!(text(&lines[1]), "| :--- |");
    }

    #[test]
    fn short_table_columns_fit_their_alignment_markers() {
        let (_, lines) = render("| A | B | C |\n|:---|:---:|---:|\n| 1 | 2 | 3 |");
        assert_eq!(text(&lines[1]), "| :- | :-: | -: |");
        assert_eq!(lines[0].width(), lines[1].width());
        assert_eq!(lines[1].width(), lines[2].width());
    }

    #[test]
    fn fenced_code_uses_only_the_language_for_highlighting() {
        let (_, lines) = render("```rust title=example\nfn main() {}\n```");
        assert_eq!(text(&lines[0]), "```rust title=example");
        assert!(lines[1].spans.iter().any(|span| span.content == "fn"));
    }

    #[test]
    fn consecutive_paragraphs_have_one_blank_line_between_them() {
        let (_, lines) = render("first paragraph\n\nsecond paragraph");
        let rendered = lines.iter().map(text).collect::<Vec<_>>();
        assert_eq!(rendered, ["first paragraph", "", "second paragraph"]);
    }

    #[test]
    fn all_hard_breaks_keep_the_list_continuation_indent() {
        let (_, lines) = render("- first  \n  second  \n  third");
        let rows: Vec<_> = lines.iter().map(text).collect();
        assert_eq!(rows, ["- first", "  second", "  third", ""]);
    }

    #[test]
    fn tight_lists_do_not_gain_blank_lines_between_items() {
        let (_, lines) = render(
            "- one
- two
- three",
        );
        let rendered = lines.iter().map(text).collect::<Vec<_>>();
        assert_eq!(rendered, ["- one", "- two", "- three", ""]);
    }

    #[test]
    fn indented_code_does_not_gain_fences() {
        let (_, lines) = render("    let answer = 42;\n    assert!(answer);");
        let rendered = lines.iter().map(text).collect::<Vec<_>>();
        assert_eq!(rendered, ["let answer = 42;", "assert!(answer);", ""]);

        let (_, fenced) = render("```\nplain text\n```");
        let rendered = fenced.iter().map(text).collect::<Vec<_>>();
        assert_eq!(rendered, ["```", "plain text", "```", ""]);
    }

    #[test]
    fn user_softbreaks_stay_on_separate_lines() {
        let theme = Theme::from(&crate::config::Config::default());
        let user = user_markdown_lines(
            "first
second
third",
            &theme,
        );
        assert_eq!(
            user.iter().map(text).collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
        let assistant = markdown_lines(
            "first
second",
            &theme,
        );
        assert_eq!(text(&assistant[0]), "first second");
    }

    #[test]
    fn tables_are_aligned_with_markdown_column_rules() {
        let (_, lines) = render("| Name | Count |\n|:-----|------:|\n| foo | 1 |\n| longer | 22 |");
        assert!(lines.iter().any(|line| text(line).starts_with("| Name")));
        assert!(lines.iter().any(|line| text(line).contains("-:")));
        assert!(lines.iter().any(|line| text(line).contains("22")));
        let numbers = lines.iter().find(|line| text(line).contains("22")).unwrap();
        assert_eq!(text(numbers), "| longer |    22 |");
    }

    #[test]
    fn headings_have_one_blank_line_above_and_below() {
        let (_, lines) = render("intro\n\n# Title\nbody\n## Second\n\nnext");
        let rendered = lines.iter().map(text).collect::<Vec<_>>();
        assert_eq!(
            rendered,
            ["intro", "", "Title", "", "body", "", "Second", "", "next",]
        );
    }

    #[test]
    fn leading_heading_does_not_gain_a_blank_line_above() {
        let (_, lines) = render("# Title\n\nbody");
        let rendered = lines.iter().map(text).collect::<Vec<_>>();
        assert_eq!(rendered, ["Title", "", "body"]);
    }

    #[test]
    fn softbreaks_become_spaces_and_third_level_headings_keep_hashes() {
        let (_, lines) = render("one\ntwo\n\n### Third");
        assert_eq!(text(&lines[0]), "one two");
        assert!(lines.iter().any(|line| text(line) == "### Third"));
    }
}

#[derive(Default)]
struct Table {
    alignments: Vec<Alignment>,
    rows: Vec<TableRow>,
    current_row: Vec<Vec<Span<'static>>>,
    current_cell: Vec<Span<'static>>,
    header: bool,
}

struct TableRow {
    cells: Vec<Vec<Span<'static>>>,
    header: bool,
}

impl Table {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            ..Self::default()
        }
    }

    fn start_row(&mut self, header: bool) {
        self.header = header;
        self.current_row.clear();
    }

    fn finish_cell(&mut self) {
        self.current_row
            .push(std::mem::take(&mut self.current_cell));
    }

    fn finish_row(&mut self) {
        self.rows.push(TableRow {
            cells: std::mem::take(&mut self.current_row),
            header: self.header,
        });
    }

    fn render(self) -> Vec<Line<'static>> {
        let columns = self
            .rows
            .iter()
            .map(|row| row.cells.len())
            .max()
            .unwrap_or(0);
        // Reserve space for the alignment markers, even for empty cells.
        let mut widths = (0..columns)
            .map(|index| match self.alignments.get(index) {
                Some(Alignment::Center) => 3,
                Some(Alignment::Left | Alignment::Right) => 2,
                _ => 1,
            })
            .collect::<Vec<_>>();
        for row in &self.rows {
            for (index, cell) in row.cells.iter().enumerate() {
                widths[index] = widths[index].max(cell_width(cell));
            }
        }

        let mut output = Vec::new();
        for row in &self.rows {
            output.push(render_table_row(
                &row.cells,
                &widths,
                &self.alignments,
                row.header,
            ));
            if row.header {
                output.push(render_table_separator(&widths, &self.alignments));
            }
        }
        output
    }
}

fn cell_width(cell: &[Span<'_>]) -> usize {
    cell.iter().map(|span| span.content.width()).sum()
}

fn render_table_row(
    cells: &[Vec<Span<'static>>],
    widths: &[usize],
    alignments: &[Alignment],
    header: bool,
) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, width) in widths.iter().enumerate() {
        let cell = cells.get(index).map(Vec::as_slice).unwrap_or(&[]);
        let width_used = cell_width(cell);
        let padding = width.saturating_sub(width_used);
        let (left, right) = match alignments.get(index).unwrap_or(&Alignment::None) {
            Alignment::Right => (padding, 0),
            Alignment::Center => (padding / 2, padding - padding / 2),
            _ => (0, padding),
        };
        spans.push(Span::raw("| "));
        spans.push(Span::raw(" ".repeat(left)));
        spans.extend(cell.iter().cloned().map(|mut span| {
            if header {
                span.style = span.style.add_modifier(Modifier::BOLD);
            }
            span
        }));
        spans.push(Span::raw(" ".repeat(right)));
        spans.push(Span::raw(" "));
    }
    spans.push(Span::raw("|"));
    Line::from(spans)
}

fn render_table_separator(widths: &[usize], alignments: &[Alignment]) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, width) in widths.iter().enumerate() {
        let width = (*width).max(1);
        let marker = match alignments.get(index).unwrap_or(&Alignment::None) {
            Alignment::Left => format!(":{}", "-".repeat(width - 1)),
            Alignment::Right => format!("{}:", "-".repeat(width - 1)),
            Alignment::Center => format!(":{}:", "-".repeat(width - 2)),
            _ => "-".repeat(width),
        };
        spans.push(Span::raw(format!("| {marker} ")));
    }
    spans.push(Span::raw("|"));
    Line::from(spans)
}
