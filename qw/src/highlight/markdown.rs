use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::theme::Theme;

/// A rendered line and the links it exposes to the pointer. Columns are cells
/// of the unwrapped line.
#[derive(Debug, Default, Clone)]
pub struct RenderedLine {
    pub line: Line<'static>,
    pub links: Vec<LinkSpan>,
}

impl From<Line<'static>> for RenderedLine {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            links: Vec::new(),
        }
    }
}

/// A link inside a rendered line. `start..end` are cell columns, and `url` is
/// what to open when the link is activated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan {
    pub start: usize,
    pub end: usize,
    pub url: String,
}

pub fn markdown_lines(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    markdown_rendered(text, theme, usize::MAX)
        .into_iter()
        .map(|rendered| rendered.line)
        .collect()
}

/// Renders Markdown for a region `width` cells wide. Tables shrink their
/// columns to fit that width instead of overflowing it.
pub fn markdown_rendered(text: &str, theme: &Theme, width: usize) -> Vec<RenderedLine> {
    markdown_rendered_with_breaks(text, theme, false, width)
}

pub fn user_markdown_rendered(text: &str, theme: &Theme, width: usize) -> Vec<RenderedLine> {
    markdown_rendered_with_breaks(text, theme, true, width)
}

fn markdown_rendered_with_breaks(
    text: &str,
    theme: &Theme,
    preserve_softbreaks: bool,
    width: usize,
) -> Vec<RenderedLine> {
    let mut renderer = Renderer::new(theme, preserve_softbreaks, width);
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH);
    for event in Parser::new_ext(text, options) {
        renderer.event(event);
    }
    renderer.finish()
}

/// A span of the line under construction, with the link it belongs to.
struct Piece {
    span: Span<'static>,
    link: Option<String>,
}

struct Renderer<'a> {
    theme: &'a Theme,
    output: Vec<RenderedLine>,
    spans: Vec<Piece>,
    style: Style,
    style_stack: Vec<Style>,
    link_stack: Vec<String>,
    prefix: String,
    continuation_prefix: String,
    prefix_style: Style,
    list_stack: Vec<Option<u64>>,
    quote_depth: usize,
    code: Option<(String, String)>,
    code_fenced: bool,
    preserve_softbreaks: bool,
    width: usize,
    table: Option<Table>,
}

impl<'a> Renderer<'a> {
    fn new(theme: &'a Theme, preserve_softbreaks: bool, width: usize) -> Self {
        Self {
            theme,
            output: Vec::new(),
            spans: Vec::new(),
            style: Style::default(),
            style_stack: Vec::new(),
            link_stack: Vec::new(),
            prefix: String::new(),
            continuation_prefix: String::new(),
            prefix_style: Style::default(),
            list_stack: Vec::new(),
            quote_depth: 0,
            code: None,
            code_fenced: false,
            preserve_softbreaks,
            width,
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
                self.output.push(
                    Line::from(Span::styled(
                        "----------------------------------------",
                        Style::default().fg(self.theme.fg_light),
                    ))
                    .into(),
                );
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
                    self.output.push(
                        Line::from(Span::styled(
                            format!("```{}", self.code.as_ref().unwrap().0),
                            Style::default().fg(self.theme.fg_light),
                        ))
                        .into(),
                    );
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
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                let style = self.style.fg(self.theme.accent);
                self.push_style(style.add_modifier(Modifier::UNDERLINED));
                self.link_stack.push(dest_url.to_string());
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
                    self.output.extend(table.render(self.width));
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
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => self.pop_style(),
            TagEnd::Link | TagEnd::Image => {
                self.pop_style();
                self.link_stack.pop();
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            if !self.link_stack.is_empty() {
                self.span(part, self.style);
            } else {
                self.prose(part);
            }
            if parts.peek().is_some() {
                self.finish_line();
            }
        }
    }

    /// Renders prose, turning bare URLs into links.
    fn prose(&mut self, text: &str) {
        for (segment, url) in bare_urls(text) {
            match url {
                Some(url) => {
                    let style = self
                        .style
                        .fg(self.theme.accent)
                        .add_modifier(Modifier::UNDERLINED);
                    self.push_piece(Span::styled(segment.to_owned(), style), Some(url));
                }
                None => self.span(segment, self.style),
            }
        }
    }

    fn span(&mut self, text: impl Into<String>, style: Style) {
        let text = text.into();
        let link = self.link_stack.last().cloned();
        self.push_piece(Span::styled(text, style), link);
    }

    fn push_piece(&mut self, span: Span<'static>, link: Option<String>) {
        if span.content.is_empty() {
            return;
        }
        let piece = Piece { span, link };
        if let Some(table) = &mut self.table {
            table.current_cell.push(piece);
        } else {
            self.spans.push(piece);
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
        let mut links = Vec::new();
        let mut column = 0;
        if !prefix.is_empty() {
            column += prefix.width();
            spans.push(Span::styled(prefix, self.prefix_style));
        }
        for piece in std::mem::take(&mut self.spans) {
            let width = piece.span.content.width();
            if let Some(url) = &piece.link {
                push_link(&mut links, url, column, column + width);
            }
            column += width;
            spans.push(piece.span);
        }
        if spans.iter().any(|span| !span.content.trim().is_empty()) {
            self.output.push(RenderedLine {
                line: Line::from(spans),
                links,
            });
        }
        self.prefix.clone_from(&self.continuation_prefix);
    }

    fn blank(&mut self) {
        self.finish_line();
        if self.output.last().is_some_and(|rendered| {
            rendered
                .line
                .spans
                .iter()
                .any(|span| !span.content.trim().is_empty())
        }) {
            self.output.push(Line::default().into());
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
                self.output
                    .extend(lines.into_iter().map(RenderedLine::from));
            } else {
                self.output.extend(body.lines().map(|line| {
                    RenderedLine::from(Line::from(Span::styled(
                        line.to_owned(),
                        Style::default().fg(self.theme.fg_light),
                    )))
                }));
            }
        } else {
            self.output.extend(
                super::highlight_code(language, &body, self.theme)
                    .into_iter()
                    .map(RenderedLine::from),
            );
        }
        if self.code_fenced {
            self.output.push(
                Line::from(Span::styled(
                    "```",
                    Style::default().fg(self.theme.fg_light),
                ))
                .into(),
            );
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

    fn finish(mut self) -> Vec<RenderedLine> {
        self.finish_code();
        self.finish_line();
        self.output
    }
}

/// Appends a link to `links`, merging it with the previous one when they touch.
fn push_link(links: &mut Vec<LinkSpan>, url: &str, start: usize, end: usize) {
    if start >= end {
        return;
    }
    match links.last_mut() {
        Some(last) if last.url == url && last.end == start => last.end = end,
        _ => links.push(LinkSpan {
            start,
            end,
            url: url.to_owned(),
        }),
    }
}

/// Prefixes that start a bare URL in prose. `www.` links are opened as HTTPS.
const URL_PREFIXES: [&str; 3] = ["https://", "http://", "www."];
/// Characters no URL contains, and that therefore end one.
const URL_TERMINATORS: [char; 5] = ['<', '>', '"', '`', '\\'];
/// Punctuation that ends a sentence rather than the URL before it.
const URL_TRAILERS: [char; 10] = ['.', ',', ';', ':', '!', '?', '\'', '"', '*', '_'];

/// Splits prose into text and bare URLs, each with the URL to open.
fn bare_urls(text: &str) -> Vec<(&str, Option<String>)> {
    let mut candidates = URL_PREFIXES
        .iter()
        .flat_map(|prefix| text.match_indices(prefix))
        .filter(|(start, prefix)| url_boundary(text, *start, prefix))
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(start, _)| *start);

    let mut segments = Vec::new();
    let mut plain_start = 0;
    let mut taken_until = 0;
    for (start, prefix) in candidates {
        if start < taken_until {
            continue;
        }
        let Some(end) = url_end(text, start) else {
            continue;
        };
        let visible = &text[start..end];
        let url = if prefix == "www." {
            format!("https://{visible}")
        } else {
            visible.to_owned()
        };
        if plain_start < start {
            segments.push((&text[plain_start..start], None));
        }
        segments.push((visible, Some(url)));
        plain_start = end;
        taken_until = end;
    }
    if plain_start < text.len() {
        segments.push((&text[plain_start..], None));
    }
    segments
}

/// URLs start at a word boundary, never in the middle of another word.
fn url_boundary(text: &str, start: usize, prefix: &str) -> bool {
    if start > 0 {
        let previous = text[..start]
            .chars()
            .next_back()
            .expect("start is a boundary");
        if previous.is_alphanumeric() || matches!(previous, '/' | '.' | ':' | '@' | '_') {
            return false;
        }
    }
    prefix != "www." || text[start + prefix.len()..].contains('.')
}

/// Returns the end of the URL starting at `start`, or `None` when the text
/// after the prefix does not look like a URL.
fn url_end(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    let scheme = URL_PREFIXES
        .iter()
        .copied()
        .find(|prefix| rest.starts_with(prefix))
        .expect("candidates start with a URL prefix");
    let mut end = rest.len();
    for (index, character) in rest.char_indices().skip(scheme.len()) {
        if character.is_whitespace() || URL_TERMINATORS.contains(&character) {
            end = index;
            break;
        }
    }
    let mut end = start + end;
    loop {
        let visible = &text[start..end];
        let last = visible.chars().next_back()?;
        if !URL_TRAILERS.contains(&last) && !is_unmatched_closer(visible, last) {
            break;
        }
        end -= last.len_utf8();
    }
    let visible = &text[start..end];
    (visible.len() > scheme.len()).then_some(end).filter(|_| {
        scheme != "www."
            || visible[scheme.len()..]
                .split('/')
                .next()
                .is_some_and(|host| host.contains('.'))
    })
}

/// Closing brackets only belong to a URL when they are balanced inside it.
fn is_unmatched_closer(url: &str, last: char) -> bool {
    let (open, close) = match last {
        ')' => ('(', ')'),
        ']' => ('[', ']'),
        '}' => ('{', '}'),
        _ => return false,
    };
    url.matches(close).count() > url.matches(open).count()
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

    fn rendered(text: &str) -> (Theme, Vec<RenderedLine>) {
        rendered_in(text, usize::MAX)
    }

    fn rendered_in(text: &str, width: usize) -> (Theme, Vec<RenderedLine>) {
        let theme = Theme::from(&crate::config::Config::default());
        let lines = markdown_rendered(text, &theme, width);
        (theme, lines)
    }

    fn link_of(rendered: &RenderedLine, text: &str) -> LinkSpan {
        rendered
            .line
            .spans
            .iter()
            .find(|span| span.content.contains(text))
            .and_then(|_| rendered.links.iter().find(|link| link.url.contains(text)))
            .cloned()
            .expect("link span")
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
        let user = user_markdown_rendered(
            "first
second
third",
            &theme,
            usize::MAX,
        )
        .into_iter()
        .map(|rendered| rendered.line)
        .collect::<Vec<_>>();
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
    fn bare_urls_are_underlined_and_clickable() {
        let (theme, lines) = rendered("see https://example.com/docs for more");
        let line = &lines[0];
        assert_eq!(text(&line.line), "see https://example.com/docs for more");
        let link = link_of(line, "https://example.com/docs");
        assert_eq!(link.url, "https://example.com/docs");
        assert_eq!(link.start, 4);
        assert_eq!(link.end, 4 + "https://example.com/docs".len());
        let span = line
            .line
            .spans
            .iter()
            .find(|span| span.content.starts_with("https://"))
            .unwrap();
        assert_eq!(span.style.fg, Some(theme.accent));
        assert!(span.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn markdown_links_record_their_destination() {
        let (_, lines) = rendered("[docs](https://example.com/docs)");
        let line = &lines[0];
        assert_eq!(text(&line.line), "docs");
        assert_eq!(line.links.len(), 1);
        assert_eq!(line.links[0].url, "https://example.com/docs");
        assert_eq!(line.links[0].start, 0);
        assert_eq!(line.links[0].end, 4);
    }

    #[test]
    fn formatted_link_labels_keep_their_destination_after_nested_markup() {
        let (_, lines) =
            rendered("[**bold** and *italic* then https://other.test](https://example.com) after");
        assert_eq!(
            lines[0].links,
            [LinkSpan {
                start: 0,
                end: "bold and italic then https://other.test".len(),
                url: "https://example.com".into(),
            }]
        );
    }

    #[test]
    fn urls_in_code_are_not_links() {
        let (_, lines) = rendered("`https://example.com`\n\n```\nhttps://example.com\n```");
        assert!(lines.iter().all(|line| line.links.is_empty()));
    }

    #[test]
    fn bare_urls_trim_sentence_punctuation_and_unbalanced_brackets() {
        let (_, lines) = rendered("(https://example.com/a), see https://example.com/b.");
        let urls = lines[0]
            .links
            .iter()
            .map(|link| link.url.clone())
            .collect::<Vec<_>>();
        assert_eq!(urls, ["https://example.com/a", "https://example.com/b"]);
        // Brackets that the URL itself balances stay part of the link.
        let (_, lines) = rendered("https://example.com/a(b)");
        assert_eq!(lines[0].links[0].url, "https://example.com/a(b)");
    }

    #[test]
    fn www_urls_open_over_https_and_keep_their_text() {
        let (_, lines) = rendered("visit www.example.com/docs now");
        let line = &lines[0];
        assert_eq!(text(&line.line), "visit www.example.com/docs now");
        assert_eq!(line.links[0].url, "https://www.example.com/docs");
        assert_eq!(line.links[0].start, 6);
    }

    #[test]
    fn table_cells_expose_links_at_their_rendered_columns() {
        let (_, lines) =
            rendered("| Site | Link |\n| --- | --- |\n| docs | https://example.com/docs |");
        let row = lines
            .iter()
            .find(|line| text(&line.line).contains("docs"))
            .unwrap();
        let column = text(&row.line).find("https://").unwrap();
        assert_eq!(
            row.links,
            [LinkSpan {
                start: column,
                end: column + "https://example.com/docs".len(),
                url: "https://example.com/docs".into(),
            }]
        );
    }

    #[test]
    fn links_inside_lists_are_offset_by_their_marker() {
        let (_, lines) = rendered("- https://example.com/a\n- second");
        let line = lines
            .iter()
            .find(|line| text(&line.line).contains("example"))
            .unwrap();
        assert_eq!(line.links[0].start, 2);
    }

    #[test]
    fn tables_shrink_columns_to_fit_the_width() {
        let table = "| Name | Notes |\n| --- | --- |\n| alpha | a long description |";
        let (_, lines) = rendered_in(table, 24);
        let rows = lines
            .iter()
            .map(|line| text(&line.line))
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3, "{rows:?}");
        for row in &rows {
            assert_eq!(row.width(), 24, "{rows:?}");
        }
        // The short column keeps its text while the long one is ellipsized.
        assert_eq!(rows[0], "| Name  | Notes        |", "{rows:?}");
        assert_eq!(rows[1], "| ----- | ------------ |", "{rows:?}");
        assert_eq!(rows[2], "| alpha | a long desc… |", "{rows:?}");
    }

    #[test]
    fn tables_that_fit_keep_their_natural_width() {
        let table = "| Name | Notes |\n| --- | --- |\n| alpha | a long description |";
        let (_, natural) = rendered(table);
        let (_, fitted) = rendered_in(table, 80);
        let natural = natural
            .iter()
            .map(|line| text(&line.line))
            .collect::<Vec<_>>();
        let fitted = fitted
            .iter()
            .map(|line| text(&line.line))
            .collect::<Vec<_>>();
        assert_eq!(natural, fitted);
        assert!(natural[0].width() < 80);
    }

    #[test]
    fn shrunk_table_cells_keep_their_links_in_place() {
        let table = "| Site | Link |\n| --- | --- |\n| docs | https://example.com/docs |";
        let (_, lines) = rendered_in(table, 32);
        for line in &lines {
            assert!(text(&line.line).width() <= 32, "{}", text(&line.line));
        }
        let row = lines
            .iter()
            .find(|line| text(&line.line).contains("https"))
            .unwrap();
        let row_text = text(&row.line);
        let start = row_text.find("https").unwrap();
        let link = &row.links[0];
        assert_eq!(link.url, "https://example.com/docs");
        assert_eq!(link.start, start);
        let shown = &row_text[link.start..link.end];
        assert_eq!(shown, "https://example.com/", "{row_text}");
    }

    #[test]
    fn tables_too_narrow_for_markers_keep_the_marker_width() {
        let table = "| A | B | C |\n|:---|:---:|---:|\n| 1 | 2 | 3 |";
        let (_, lines) = rendered_in(table, 4);
        let rows = lines
            .iter()
            .map(|line| text(&line.line))
            .collect::<Vec<_>>();
        assert_eq!(rows[1], "| :- | :-: | -: |");
        assert_eq!(rows[0].width(), rows[1].width());
        assert_eq!(rows[1].width(), rows[2].width());
    }

    #[test]
    fn links_after_prefixes_count_the_prefix_width() {
        let (_, lines) = rendered("# see https://example.com/a");
        assert_eq!(lines[0].links[0].start, "see ".len());
        let (_, lines) = rendered("### see https://example.com/a");
        assert_eq!(lines[0].links[0].start, "### see ".len());
        let (_, lines) = rendered("> see https://example.com/a");
        assert_eq!(text(&lines[0].line), "| see https://example.com/a");
        assert_eq!(lines[0].links[0].start, "| see ".len());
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
    current_row: Vec<Vec<Piece>>,
    current_cell: Vec<Piece>,
    header: bool,
}

struct TableRow {
    cells: Vec<Vec<Piece>>,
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

    fn render(self, max_width: usize) -> Vec<RenderedLine> {
        let columns = self
            .rows
            .iter()
            .map(|row| row.cells.len())
            .max()
            .unwrap_or(0);
        // Reserve space for the alignment markers, even for empty cells.
        let minimums = (0..columns)
            .map(|index| match self.alignments.get(index) {
                Some(Alignment::Center) => 3,
                Some(Alignment::Left | Alignment::Right) => 2,
                _ => 1,
            })
            .collect::<Vec<_>>();
        let mut widths = minimums.clone();
        for row in &self.rows {
            for (index, cell) in row.cells.iter().enumerate() {
                widths[index] = widths[index].max(cell_width(cell));
            }
        }
        fit_widths(&mut widths, &minimums, max_width);

        let mut output = Vec::new();
        for row in &self.rows {
            output.push(render_table_row(
                &row.cells,
                &widths,
                &self.alignments,
                row.header,
            ));
            if row.header {
                output.push(render_table_separator(&widths, &self.alignments).into());
            }
        }
        output
    }
}

fn cell_width(cell: &[Piece]) -> usize {
    cell.iter().map(|piece| piece.span.content.width()).sum()
}

/// Shrinks the widest columns until the table fits `max_width`, never below the
/// space a column's alignment marker needs.
fn fit_widths(widths: &mut [usize], minimums: &[usize], max_width: usize) {
    // Each column spends three cells on `| ` and the trailing padding, and the
    // row spends one more on the closing bar.
    let overhead = widths.len() * 3 + 1;
    let budget = max_width.saturating_sub(overhead);
    let mut total = widths.iter().sum::<usize>();
    while total > budget {
        let widest = widths
            .iter()
            .enumerate()
            .filter(|(index, width)| **width > minimums[*index])
            .max_by_key(|(index, width)| (**width, std::cmp::Reverse(*index)))
            .map(|(index, _)| index);
        let Some(index) = widest else {
            break;
        };
        widths[index] -= 1;
        total -= 1;
    }
}

/// Keeps the pieces of a cell that fit `limit` cells, cutting a span at a
/// grapheme boundary when the cell has to be shortened.
fn truncate_pieces(cell: &[Piece], limit: usize) -> Vec<Piece> {
    let mut output = Vec::new();
    let mut remaining = limit;
    for piece in cell {
        if remaining == 0 {
            break;
        }
        let width = piece.span.content.width();
        if width <= remaining {
            remaining -= width;
            output.push(Piece {
                span: piece.span.clone(),
                link: piece.link.clone(),
            });
            continue;
        }
        let mut text = String::new();
        for grapheme in piece.span.content.graphemes(true) {
            let width = grapheme.width();
            if width > remaining {
                break;
            }
            text.push_str(grapheme);
            remaining -= width;
        }
        if !text.is_empty() {
            output.push(Piece {
                span: Span::styled(text, piece.span.style),
                link: piece.link.clone(),
            });
        }
        break;
    }
    output
}

fn render_table_row(
    cells: &[Vec<Piece>],
    widths: &[usize],
    alignments: &[Alignment],
    header: bool,
) -> RenderedLine {
    let mut spans = Vec::new();
    let mut links = Vec::new();
    let mut column = 0;
    for (index, width) in widths.iter().enumerate() {
        let cell = cells.get(index).map(Vec::as_slice).unwrap_or(&[]);
        // A cell that overflows its column keeps one cell for the ellipsis.
        let overflow = cell_width(cell) > *width;
        let truncated = overflow.then(|| truncate_pieces(cell, width.saturating_sub(1)));
        let pieces = truncated.as_deref().unwrap_or(cell);
        let width_used = cell_width(pieces) + usize::from(overflow);
        let padding = width.saturating_sub(width_used);
        let (left, right) = match alignments.get(index).unwrap_or(&Alignment::None) {
            Alignment::Right => (padding, 0),
            Alignment::Center => (padding / 2, padding - padding / 2),
            _ => (0, padding),
        };
        spans.push(Span::raw("| "));
        spans.push(Span::raw(" ".repeat(left)));
        column += 2 + left;
        for piece in pieces {
            let width = piece.span.content.width();
            let mut span = piece.span.clone();
            if header {
                span.style = span.style.add_modifier(Modifier::BOLD);
            }
            if let Some(url) = &piece.link {
                push_link(&mut links, url, column, column + width);
            }
            column += width;
            spans.push(span);
        }
        if overflow {
            let style = if header {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            spans.push(Span::styled("…", style));
            column += 1;
        }
        spans.push(Span::raw(" ".repeat(right)));
        spans.push(Span::raw(" "));
        column += right + 1;
    }
    spans.push(Span::raw("|"));
    RenderedLine {
        line: Line::from(spans),
        links,
    }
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
