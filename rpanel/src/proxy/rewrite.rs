use std::fmt::Write;

use html5gum::{
    Span, State, Tokenizer,
    emitters::callback::{CallbackEmitter, CallbackEvent},
};

#[derive(Clone, Copy)]
pub(super) enum DocumentKind {
    Html,
    Xhtml,
    Css,
}

impl DocumentKind {
    /// Insert prefixes without reserializing the document or changing unrelated bytes.
    pub(super) fn rewrite(self, text: &str, prefix: &str) -> Option<String> {
        let css_prefix = escape_css(prefix);
        let mut edit = Insertions::new(text);
        match self {
            Self::Html | Self::Xhtml => {
                rewrite_html(&mut edit, prefix, &css_prefix, matches!(self, Self::Xhtml));
            }
            Self::Css => rewrite_css(text, |at| edit.insert(at, &css_prefix), prefix),
        }
        edit.finish()
    }
}

fn rewrite_html(edit: &mut Insertions<'_>, prefix: &str, css_prefix: &str, xhtml: bool) {
    let text = edit.text;
    let html_prefix = escape_attribute(prefix);
    let style_prefix = escape_attribute(css_prefix);
    let mut style_tag = false;
    let mut in_style = false;
    let mut attribute = None;
    let mut emitter = CallbackEmitter::new(
        |event: CallbackEvent<'_>, span: Span<usize>| -> Option<State> {
            match event {
                CallbackEvent::OpenStartTag { name } => {
                    style_tag = name == b"style";
                    attribute = None;
                }
                CallbackEvent::CloseStartTag { self_closing } => {
                    attribute = None;
                    in_style = style_tag && !(xhtml && self_closing);
                    if xhtml && self_closing {
                        // Unlike HTML, XHTML closes even raw-text elements with `/>`.
                        return Some(State::Data);
                    }
                }
                CallbackEvent::EndTag { .. } => in_style = false,
                CallbackEvent::AttributeName { name } => {
                    attribute = match name {
                        b"href" | b"src" | b"action" | b"poster" => Some(false),
                        b"style" => Some(true),
                        _ => None,
                    };
                }
                CallbackEvent::AttributeValue { value } => {
                    if let Some(style) = attribute.take()
                        && let Some(raw) = text.get(span.start..span.end)
                        && matches!(
                            text.as_bytes().get(span.start.wrapping_sub(1)),
                            Some(b'\'' | b'"')
                        )
                    {
                        if style {
                            rewrite_css(
                                raw,
                                |at| edit.insert(span.start + at, &style_prefix),
                                prefix,
                            );
                        } else if raw.starts_with('/')
                            && std::str::from_utf8(value)
                                .is_ok_and(|path| needs_prefix(path, prefix))
                        {
                            edit.insert(span.start, &html_prefix);
                        }
                    }
                }
                CallbackEvent::String { .. } if in_style => {
                    if let Some(raw) = text.get(span.start..span.end) {
                        rewrite_css(raw, |at| edit.insert(span.start + at, css_prefix), prefix);
                    }
                }
                _ => {}
            }
            None
        },
    );
    // Switch tokenizer states for script/style (and other raw-text elements)
    // so their content is not mistaken for markup.
    emitter.naively_switch_states(true);
    let mut tokenizer = Tokenizer::new_with_emitter(text, emitter);
    while let Some(Ok(state)) = tokenizer.next() {
        tokenizer.set_state(state);
    }
}

/// Find literal CSS url() values, skipping comments and unrelated strings.
fn rewrite_css(text: &str, mut insert: impl FnMut(usize), prefix: &str) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/*") {
            let Some(end) = text[i + 2..].find("*/") else {
                break;
            };
            i += end + 4;
        } else if matches!(bytes[i], b'\'' | b'"') {
            i = quoted_end(bytes, i).map_or(bytes.len(), |end| end + 1);
        } else if bytes
            .get(i..i + 4)
            .is_some_and(|start| start.eq_ignore_ascii_case(b"url("))
            && (i == 0 || !is_identifier(bytes[i - 1]))
        {
            i += 4;
            let mut start = skip_space(bytes, i);
            let Some(&first) = bytes.get(start) else {
                break;
            };
            let end = if matches!(first, b'\'' | b'"') {
                let Some(end) = quoted_end(bytes, start) else {
                    break;
                };
                start += 1;
                i = skip_space(bytes, end + 1);
                end
            } else {
                i = start;
                while let Some(&byte) = bytes.get(i) {
                    match byte {
                        b'\\' => {
                            let Some(end) = css_escape_end(bytes, i) else {
                                break;
                            };
                            i = end;
                        }
                        b')' | b'\'' | b'"' | b'(' => break,
                        c if c.is_ascii_whitespace() => break,
                        _ => i += 1,
                    }
                }
                let end = i;
                i = skip_space(bytes, i);
                end
            };
            if bytes.get(i) == Some(&b')') {
                if needs_prefix(&text[start..end], prefix) {
                    insert(start);
                }
                i += 1;
            }
        } else if bytes[i] == b'\\' {
            i += 2;
        } else {
            i += 1;
        }
    }
}

fn css_escape_end(bytes: &[u8], slash: usize) -> Option<usize> {
    let start = slash + 1;
    match *bytes.get(start)? {
        b'\r' | b'\n' | b'\x0c' => None,
        byte if byte.is_ascii_hexdigit() => {
            let mut end = start + 1;
            while end < start + 6 && bytes.get(end).is_some_and(u8::is_ascii_hexdigit) {
                end += 1;
            }
            Some(match bytes.get(end..) {
                Some([b'\r', b'\n', ..]) => end + 2,
                Some([byte, ..]) if byte.is_ascii_whitespace() => end + 1,
                _ => end,
            })
        }
        _ => Some(start + 1),
    }
}

fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

fn quoted_end(bytes: &[u8], start: usize) -> Option<usize> {
    let quote = bytes[start];
    let mut i = start + 1;
    while let Some(&byte) = bytes.get(i) {
        if byte == quote {
            return Some(i);
        }
        i += if byte == b'\\' { 2 } else { 1 };
    }
    None
}

fn is_identifier(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || !byte.is_ascii() || matches!(byte, b'-' | b'_' | b'\\')
}

pub(super) fn needs_prefix(path: &str, prefix: &str) -> bool {
    is_root_relative(path)
        && !path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

pub(super) fn is_root_relative(path: &str) -> bool {
    path.strip_prefix('/')
        .is_some_and(|rest| !rest.starts_with(['/', '\\']))
}

fn escape_attribute(prefix: &str) -> String {
    let mut escaped = String::new();
    for c in prefix.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

fn escape_css(prefix: &str) -> String {
    let mut escaped = String::new();
    for c in prefix.chars() {
        if c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | '\\' | '<') {
            let _ = write!(escaped, "\\{:x} ", c as u32);
        } else {
            escaped.push(c);
        }
    }
    escaped
}

struct Insertions<'a> {
    text: &'a str,
    copied: usize,
    result: Option<String>,
}

impl<'a> Insertions<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            copied: 0,
            result: None,
        }
    }

    fn insert(&mut self, at: usize, prefix: &str) {
        let Some(unmodified) = self.text.get(self.copied..at) else {
            return;
        };
        let out = self
            .result
            .get_or_insert_with(|| String::with_capacity(self.text.len() + 256));
        out.push_str(unmodified);
        out.push_str(prefix);
        self.copied = at;
    }

    fn finish(self) -> Option<String> {
        self.result.map(|mut out| {
            out.push_str(&self.text[self.copied..]);
            out
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_markup_but_not_script_strings_comments_or_unquoted_attributes() {
        let input = r#"<!-- href="/comment" --><a href = '/back'><img src="/img"><img src=/unquoted><script src="/js">const view = '<a href="/example">'; var image = 'url(/img)';</script>"#;
        let expected = r#"<!-- href="/comment" --><a href = '/app/back'><img src="/app/img"><img src=/unquoted><script src="/app/js">const view = '<a href="/example">'; var image = 'url(/img)';</script>"#;
        assert_eq!(
            DocumentKind::Html.rewrite(input, "/app").as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn preserves_markup_after_an_xhtml_self_closing_script() {
        let input = r#"<script src="/js"/><a href="/home">Home</a>"#;
        assert_eq!(
            DocumentKind::Xhtml.rewrite(input, "/app").as_deref(),
            Some(r#"<script src="/app/js"/><a href="/app/home">Home</a>"#)
        );
    }

    #[test]
    fn rewrites_css_urls_that_include_escapes() {
        let input = r#"a { background: url(/icons/a\).svg), url(/icons/\61 .svg); }"#;
        assert_eq!(
            DocumentKind::Css.rewrite(input, "/app").as_deref(),
            Some(r#"a { background: url(/app/icons/a\).svg), url(/app/icons/\61 .svg); }"#)
        );
    }

    #[test]
    fn respects_prefix_boundaries() {
        let input = r#"<a href="/app"> <a href="/app?x"> <a href="/app#x"> <a href="/app/x"> <a href="//cdn.test/x">"#;
        assert_eq!(DocumentKind::Html.rewrite(input, "/app"), None);
        assert_eq!(
            DocumentKind::Html
                .rewrite(r#"<a href="/"><a href="/apple">"#, "/app")
                .as_deref(),
            Some(r#"<a href="/app/"><a href="/app/apple">"#)
        );
    }

    #[test]
    fn rewrites_stylesheets_and_inline_styles_without_rewriting_strings_or_comments() {
        let css = r#"/* url(/comment) */ a { content: "url(/text)"; background:url(/bg); border-image:url( '/edge' ); src: url(//cdn.test/x); filter:curl(/x); }"#;
        let expected = r#"/* url(/comment) */ a { content: "url(/text)"; background:url(/app/bg); border-image:url( '/app/edge' ); src: url(//cdn.test/x); filter:curl(/x); }"#;
        assert_eq!(
            DocumentKind::Css.rewrite(css, "/app").as_deref(),
            Some(expected)
        );
        let html =
            r#"<style>a { background: url(/bg) }</style><a style='background: url("/img")'>"#;
        let expected = r#"<style>a { background: url(/app/bg) }</style><a style='background: url("/app/img")'>"#;
        assert_eq!(
            DocumentKind::Html.rewrite(html, "/app").as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn escapes_prefix_for_the_context() {
        let input = r#"<a href='/link' style="background:url('/image')">"#;
        let expected = r#"<a href='/rock&#39;n&amp;roll/link' style="background:url('/rock\27 n&amp;roll/image')">"#;
        assert_eq!(
            DocumentKind::Html.rewrite(input, "/rock'n&roll").as_deref(),
            Some(expected)
        );
    }
}
