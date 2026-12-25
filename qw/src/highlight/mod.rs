//! Markdown code-block highlighting backed by bat's curated syntect grammars.

mod markdown;
mod mermaid;

pub use markdown::{
    LinkSpan, RenderedLine, markdown_lines, markdown_rendered, user_markdown_rendered,
};

use std::sync::LazyLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{
    Color as SyntectColor, FontStyle, ScopeSelectors, StyleModifier, Theme as SyntectTheme,
    ThemeItem, ThemeSettings,
};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;
use two_face::re_exports::syntect;

use crate::config::SyntaxColors;
use crate::theme::{Rgb, Theme};

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

pub(super) fn highlight_code(language: &str, code: &str, theme: &Theme) -> Vec<Line<'static>> {
    let syntax = SYNTAX_SET
        .find_syntax_by_token(language)
        .unwrap_or_else(|| SYNTAX_SET.find_syntax_plain_text());
    let candidates = std::iter::once(language)
        .chain(std::iter::once(syntax.name.as_str()))
        .chain(syntax.file_extensions.iter().map(String::as_str));
    let colors = theme.syntax.colors_for(candidates);
    let syntect_theme = build_syntect_theme(&colors, theme.fg);
    let mut highlighter = HighlightLines::new(syntax, &syntect_theme);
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

/// Translate a resolved palette into a syntect theme. Selectors follow the
/// Emacs font-lock faces the palette was derived from.
fn build_syntect_theme(colors: &SyntaxColors, foreground: Color) -> SyntectTheme {
    let mut scopes = Vec::new();
    let mut item = |selectors: &str, color: Rgb| {
        scopes.push(ThemeItem {
            scope: selectors
                .parse::<ScopeSelectors>()
                .expect("static scope selectors are valid"),
            style: StyleModifier {
                foreground: Some(syntect_color(color)),
                background: None,
                font_style: None,
            },
        });
    };

    item("comment, punctuation.definition.comment", colors.comment);
    item("keyword, storage.modifier", colors.keyword);
    item("string, punctuation.definition.string", colors.string);
    item("constant.numeric", colors.number);
    item(
        "constant.language, constant.character, constant.other, support.constant",
        colors.constant,
    );
    item(
        "entity.name.function, entity.name.function-call, variable.function",
        colors.function,
    );
    item(
        "support.function, support.class, support.other",
        colors.builtin,
    );
    item(
        "entity.name.type, entity.name.class, entity.name.namespace, support.type",
        colors.type_name,
    );
    item("storage.type", colors.storage);
    item(
        "variable, variable.parameter, variable.other, variable.language",
        colors.variable,
    );
    item("keyword.operator", colors.operator);
    item("meta.preprocessor", colors.preprocessor);
    item("entity.name.tag", colors.tag);
    item("entity.other.attribute-name", colors.attribute);
    item("punctuation", colors.punctuation);
    item("invalid", colors.invalid);

    SyntectTheme {
        name: Some("qw".to_owned()),
        author: None,
        settings: ThemeSettings {
            foreground: Some(rgb_color(foreground)),
            ..ThemeSettings::default()
        },
        scopes,
    }
}

fn syntect_color(color: Rgb) -> SyntectColor {
    SyntectColor {
        r: color.r,
        g: color.g,
        b: color.b,
        a: 0xff,
    }
}

fn rgb_color(color: Color) -> SyntectColor {
    match color {
        Color::Rgb(r, g, b) => SyntectColor { r, g, b, a: 0xff },
        _ => SyntectColor {
            r: 0,
            g: 0,
            b: 0,
            a: 0xff,
        },
    }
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
    use crate::config::{Config, SyntaxOverride};

    fn theme() -> Theme {
        Theme::from(&Config::default())
    }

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
        let theme = theme();
        let lines = markdown_lines("Before\n```rust\nfn main() {}\n```\nAfter", &theme);
        assert_eq!(text(&lines[0]), "Before");
        assert_eq!(text(&lines[2]), "fn main() {}");
        assert_eq!(text(&lines[5]), "After");
        assert!(
            lines[2]
                .spans
                .iter()
                .any(|span| { span.content == "fn" && span.style.fg.is_some() })
        );
    }

    #[test]
    fn toml_json_and_unclosed_blocks_are_supported() {
        let theme = theme();
        let toml = markdown_lines("```toml\nanswer = 42\n```", &theme);
        assert!(toml[1].spans.len() > 1);
        let json = markdown_lines("```json\n{\"answer\": 42}\n```", &theme);
        assert!(json[1].spans.len() > 1);
        let unclosed = markdown_lines("```python\nprint('hello')", &theme);
        assert_eq!(text(&unclosed[1]), "print('hello')");
        assert!(unclosed[1].spans.len() > 1);
    }

    #[test]
    fn storage_types_follow_emacs_face_assignments() {
        let theme = theme();
        let rust = markdown_lines("```rust\nlet x: u8\n```", &theme);
        assert!(rust[1].spans.iter().any(|span| {
            span.content == "let"
                && span.style.fg == Some(theme.syntax.default.keyword.to_ratatui())
        }));

        let c = markdown_lines("```c\nint x;\n```", &theme);
        assert!(c[1].spans.iter().any(|span| {
            span.content == "int"
                && span.style.fg == Some(theme.syntax.default.storage.to_ratatui())
        }));
    }

    #[test]
    fn per_language_overrides_apply_only_to_their_language() {
        let mut config = Config::default();
        config.syntax.languages.insert(
            "rust".to_owned(),
            SyntaxOverride {
                keyword: Some(Rgb::new(0x12, 0x34, 0x56)),
                ..SyntaxOverride::default()
            },
        );
        let theme = Theme::from(&config);

        let rust = markdown_lines("```rust\nfn main() {}\n```", &theme);
        assert!(rust[1].spans.iter().any(|span| {
            span.content == "fn" && span.style.fg == Some(Color::Rgb(0x12, 0x34, 0x56))
        }));

        let python = markdown_lines("```python\ndef main():\n```", &theme);
        assert!(python[1].spans.iter().any(|span| {
            span.content == "def"
                && span.style.fg == Some(theme.syntax.default.keyword.to_ratatui())
        }));
    }
}
