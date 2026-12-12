//! Markdown code-block highlighting backed by bat's curated syntect grammars.

use std::sync::LazyLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::FontStyle;
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;
use two_face::re_exports::syntect;
use two_face::theme::{EmbeddedLazyThemeSet, EmbeddedThemeName};

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
static THEME_SET: LazyLock<EmbeddedLazyThemeSet> = LazyLock::new(two_face::theme::extra);

/// Convert assistant Markdown into plain and syntax-highlighted owned lines.
/// Fence markers are presentation details and are not rendered.
pub fn markdown_lines(text: &str) -> Vec<Line<'static>> {
    let mut output = Vec::new();
    let mut code: Option<(String, String)> = None;

    for line in text.split('\n') {
        if let Some((_, body)) = &mut code {
            if line.trim() == "```" {
                let (language, body) = code.take().unwrap();
                output.extend(highlight_code(&language, &body));
            } else {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(line);
            }
            continue;
        }

        if let Some(language) = opening_fence(line) {
            code = Some((language, String::new()));
        } else {
            output.push(Line::from(line.to_owned()));
        }
    }

    if let Some((language, body)) = code {
        output.extend(highlight_code(&language, &body));
    }
    output
}

fn opening_fence(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix("```")?;
    Some(
        rest.split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned(),
    )
}

fn highlight_code(language: &str, code: &str) -> Vec<Line<'static>> {
    let syntax = SYNTAX_SET
        .find_syntax_by_token(language)
        .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text());
    let theme = THEME_SET.get(EmbeddedThemeName::Base16OceanDark);
    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut output = Vec::new();

    for line in LinesWithEndings::from(code) {
        match highlighter.highlight_line(line, &SYNTAX_SET) {
            Ok(ranges) => {
                let spans = ranges
                    .into_iter()
                    .map(|(style, text)| {
                        Span::styled(strip_line_ending(text).to_owned(), convert_style(style))
                    })
                    .collect::<Vec<_>>();
                output.push(Line::from(spans));
            }
            Err(_) => output.push(Line::from(strip_line_ending(line).to_owned())),
        }
    }
    output
}

fn strip_line_ending(text: &str) -> &str {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .or_else(|| text.strip_suffix('\r'))
        .unwrap_or(text)
}

fn convert_style(style: syntect::highlighting::Style) -> Style {
    let foreground = style.foreground;
    let mut modifiers = Modifier::empty();
    if style.font_style.contains(FontStyle::BOLD) {
        modifiers |= Modifier::BOLD;
    }
    if style.font_style.contains(FontStyle::ITALIC) {
        modifiers |= Modifier::ITALIC;
    }
    if style.font_style.contains(FontStyle::UNDERLINE) {
        modifiers |= Modifier::UNDERLINED;
    }
    Style::default()
        .fg(Color::Rgb(foreground.r, foreground.g, foreground.b))
        .add_modifier(modifiers)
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

    #[test]
    fn required_and_extra_languages_resolve() {
        for language in [
            "python",
            "rust",
            "lua",
            "systemverilog",
            "markdown",
            "c",
            "cpp",
            "c++",
            "bash",
            "toml",
            "json",
            "yaml",
            "typescript",
            "dockerfile",
        ] {
            assert!(
                SYNTAX_SET.find_syntax_by_token(language).is_some(),
                "missing syntax for {language}"
            );
        }
    }

    #[test]
    fn fenced_code_is_highlighted_and_surrounding_text_is_preserved() {
        let lines = markdown_lines("Before\n```rust\nfn main() {}\n```\nAfter");
        assert_eq!(text(&lines[0]), "Before");
        assert_eq!(text(&lines[1]), "fn main() {}");
        assert_eq!(text(&lines[2]), "After");
        assert!(lines[1].spans.iter().any(|span| {
            span.content == "fn" && span.style.fg == Some(Color::Rgb(0xb4, 0x8e, 0xad))
        }));
    }

    #[test]
    fn toml_json_and_unclosed_blocks_are_supported() {
        let toml = markdown_lines("```toml\nanswer = 42\n```");
        assert!(toml[0].spans.len() > 1);
        let json = markdown_lines("```json\n{\"answer\": 42}\n```");
        assert!(json[0].spans.len() > 1);
        let unclosed = markdown_lines("```python\nprint('hello')");
        assert_eq!(text(&unclosed[0]), "print('hello')");
        assert!(unclosed[0].spans.len() > 1);
    }
}
