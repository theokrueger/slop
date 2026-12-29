use std::time::Duration;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{ChatBlock, format_duration, styled_heading};
use crate::chat::Timing;
use crate::highlight::RenderedLine;
use crate::theme::Theme;

const MAX_TOOL_OUTPUT_LINES: usize = 15;

pub(super) struct ToolBlock<'a> {
    pub name: &'a str,
    pub arguments: &'a str,
    pub result: &'a str,
    pub images: &'a [crate::images::ImageBlock],
    pub width: u16,
    pub is_error: bool,
    pub progress: ToolProgress,
    pub timing: Timing,
}

/// Where a tool call is in its lifecycle, which drives its background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolProgress {
    /// The provider is still streaming the call's arguments.
    Streaming,
    /// Received from the provider but not running yet.
    Pending,
    /// Executing; the result may still be streaming in.
    Running,
    /// Finished, successfully unless `is_error` is set.
    Done,
}

impl ChatBlock for ToolBlock<'_> {
    fn background(&self, theme: &Theme) -> Option<Color> {
        Some(match self.progress {
            _ if self.is_error => theme.err_bg,
            ToolProgress::Streaming | ToolProgress::Pending => theme.tool_pending_bg,
            ToolProgress::Running => theme.tool_running_bg,
            ToolProgress::Done => theme.tool_bg,
        })
    }

    fn lines(&self, theme: &Theme, show_tool_content: bool, _width: usize) -> Vec<RenderedLine> {
        let mut lines = Vec::new();
        let mut hide_success = false;
        if self.name == "agent" || self.name == "bash_background" {
            let title = if self.name == "agent" { ">" } else { "&" };
            let display = action_display(self.name, self.arguments);
            hide_success = matches!(display.action.as_deref(), Some(action) if action != "list");
            let details = match (&display.action, &display.target) {
                (Some(action), Some(target)) if !target.is_empty() => {
                    format!("{action} {target}")
                }
                (Some(action), _) => action.clone(),
                (None, _) => self.arguments.trim().to_owned(),
            };
            lines.push(styled_heading(title, &details, theme).into());
            if show_tool_content && let Some(message) = display.message {
                for line in message.trim_end_matches(['\n', '\r']).lines() {
                    lines.push(
                        Line::from(Span::styled(
                            line.trim_end_matches('\r').to_owned(),
                            Style::default().fg(theme.fg_light),
                        ))
                        .into(),
                    );
                }
            }
        } else if self.name == "view_image" {
            let path = view_image_path(self.arguments);
            lines.push(styled_heading("*", &path, theme).into());
        } else if self.name == "bash" {
            let command = bash_command(self.arguments);
            if show_tool_content {
                let mut command_lines = command.lines();
                lines.push(
                    styled_heading("$", command_lines.next().unwrap_or_default(), theme).into(),
                );
                for continuation in command_lines {
                    lines.push(
                        Line::from(Span::styled(
                            format!("  {}", continuation.trim_end()),
                            Style::default().fg(theme.fg),
                        ))
                        .into(),
                    );
                }
            } else {
                lines.push(
                    styled_heading("$", &command.replace(['\n', '\r', '\t'], " "), theme).into(),
                );
            }
        } else {
            let arguments = format_arguments(self.arguments);
            lines.push(styled_heading(self.name, &arguments, theme).into());
        }
        if self.name == "view_image" {
            if show_tool_content {
                let background = self.background(theme).unwrap_or(theme.bg);
                lines.extend(
                    ascii_image_lines(self.images, self.width, theme, background)
                        .into_iter()
                        .map(RenderedLine::from),
                );
            }
        } else {
            for (index, image) in self.images.iter().enumerate() {
                lines.push(image_marker(index, image, theme).into());
            }
        }
        let show_result =
            show_tool_content && !self.result.is_empty() && (!hide_success || self.is_error);
        if show_result {
            let output = self.result.trim_end_matches(['\n', '\r']);
            let output_lines = output.split('\n').collect::<Vec<_>>();
            let omitted = output_lines.len().saturating_sub(MAX_TOOL_OUTPUT_LINES);
            if omitted > 0 {
                lines.push(
                    Line::from(Span::styled(
                        format!("... ({omitted} earlier lines)"),
                        Style::default().fg(theme.fg_light),
                    ))
                    .into(),
                );
            }
            lines.extend(output_lines[omitted..].iter().map(|text| {
                RenderedLine::from(Line::from(Span::styled(
                    text.trim_end_matches('\r').to_owned(),
                    Style::default().fg(theme.fg_light),
                )))
            }));
        }
        lines
    }

    fn counter(&self) -> Option<String> {
        if self.progress == ToolProgress::Streaming {
            return Some("streaming".to_owned());
        }
        let args = lenient_arguments(self.arguments).unwrap_or_default();
        let budget = match self.name {
            "agent" if args["action"] != "wait" => return None,
            "bash_background" if args["action"] != "await" => return None,
            "agent" | "bash_background" => timeout_ms(&args),
            _ => args["timeout"]
                .as_f64()
                .filter(|seconds| *seconds > 0.0)
                .or_else(|| timeout_ms(&args)),
        };
        if self.timing.current.is_zero()
            && self.timing.total.is_zero()
            && !self.is_error
            && self.result.is_empty()
            && self.images.is_empty()
        {
            return Some("pending".to_owned());
        }
        if budget.is_none() && self.timing.current < Duration::from_millis(250) {
            return None;
        }
        let elapsed = format_duration(self.timing.current);
        Some(match budget {
            Some(timeout) => format!("{elapsed}/{timeout}s"),
            None => elapsed,
        })
    }

    fn single_line(&self, index: usize, show_tool_content: bool) -> bool {
        index == 0 && !show_tool_content
    }
}

struct ActionDisplay {
    action: Option<String>,
    target: Option<String>,
    message: Option<String>,
}

fn action_display(name: &str, arguments: &str) -> ActionDisplay {
    let value = lenient_arguments(arguments).unwrap_or_default();
    let action = value["action"].as_str();
    let field = |key: &str| {
        value[key]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let (target, message) = match (name, action) {
        ("agent", Some("spawn")) => (field("task_name"), field("message")),
        ("agent", Some("message")) => (field("target"), field("message")),
        ("agent", Some("stop")) => (field("target"), None),
        ("agent", Some("list")) => (field("path_prefix"), None),
        ("bash_background", Some("run")) => (field("handle"), field("command")),
        ("bash_background", Some("list")) => (field("handle_prefix"), None),
        ("bash_background", Some("rerun" | "await" | "stop" | "output")) => (field("handle"), None),
        _ => (None, None),
    };
    ActionDisplay {
        action: action.map(str::to_owned),
        target,
        message,
    }
}

fn view_image_path(arguments: &str) -> String {
    lenient_arguments(arguments)
        .and_then(|value| {
            value
                .get("path")
                .or_else(|| value.get("file_path"))
                .or_else(|| value.get("filepath"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| arguments.trim().to_owned())
}

fn image_marker(index: usize, image: &crate::images::ImageBlock, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        format!(
            "[image {}: {} · {}KB]",
            index + 1,
            image.mime_type,
            image.expected_bytes().div_ceil(1024)
        ),
        Style::default().fg(theme.fg_light),
    ))
}

fn ascii_image_lines(
    images: &[crate::images::ImageBlock],
    width: u16,
    theme: &Theme,
    background: Color,
) -> Vec<Line<'static>> {
    use base64::Engine as _;

    let mut lines = Vec::new();
    for (index, image) in images.iter().enumerate() {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(image.data.as_bytes())
            .ok()
            .and_then(|bytes| image::load_from_memory(&bytes).ok());
        let Some(decoded) = decoded else {
            lines.push(image_marker(index, image, theme));
            continue;
        };
        lines.extend(crate::ascii::image_lines(decoded, width, theme, background));
    }
    lines
}

fn bash_command(arguments: &str) -> String {
    let command = match lenient_arguments(arguments) {
        Some(serde_json::Value::Object(map)) => map
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => arguments.to_owned(),
    };
    command.replace("\r\n", "\n").replace('\r', "\n")
}

fn format_arguments(arguments: &str) -> String {
    match lenient_arguments(arguments) {
        Some(serde_json::Value::Object(map)) => map
            .iter()
            .map(|(key, value)| format!("{}: {}", unquoted(key), format_json_value(value)))
            .collect::<Vec<_>>()
            .join(", "),
        Some(value) if !value.is_null() => format_json_value(&value),
        _ => arguments.trim().to_owned(),
    }
}

/// Tool arguments can be a JSON prefix while the provider streams them.
/// Complete arguments parse normally; a partial prefix keeps every completed
/// member and any string or nesting that is still arriving.
fn lenient_arguments(arguments: &str) -> Option<serde_json::Value> {
    if arguments.trim().is_empty() {
        return None;
    }
    serde_json::from_str(arguments)
        .ok()
        .or_else(|| partial_value(arguments))
}

fn partial_value(input: &str) -> Option<serde_json::Value> {
    let mut parser = PartialJson::new(input);
    // serde_json rejects excessive nesting. Its permissive fallback must
    // also stop descending, including while an argument is still streaming.
    const MAX_DEPTH: usize = 64;
    if let Some(value) = parser.value(MAX_DEPTH) {
        return Some(value);
    }
    parser.skip_whitespace();
    (parser.peek() == Some(b'{')).then(|| serde_json::Value::Object(serde_json::Map::new()))
}

/// Scans a possibly truncated JSON document, collecting whatever is complete.
struct PartialJson<'a> {
    input: &'a str,
    position: usize,
}

impl<'a> PartialJson<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, position: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.position).copied()
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.position += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Option<serde_json::Value> {
        self.skip_whitespace();
        let rest = &self.input[self.position..];
        match self.peek()? {
            b'"' => self.string().map(serde_json::Value::String),
            b'{' if depth > 0 => self.object(depth - 1),
            b'[' if depth > 0 => self.array(depth - 1),
            b't' if rest.starts_with("true") => {
                self.position += 4;
                Some(serde_json::Value::Bool(true))
            }
            b'f' if rest.starts_with("false") => {
                self.position += 5;
                Some(serde_json::Value::Bool(false))
            }
            b'n' if rest.starts_with("null") => {
                self.position += 4;
                Some(serde_json::Value::Null)
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn object(&mut self, depth: usize) -> Option<serde_json::Value> {
        let mut map = serde_json::Map::new();
        self.position += 1;
        let mut closed = false;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'}') => {
                    self.position += 1;
                    closed = true;
                    break;
                }
                Some(b'"') => {}
                _ => break,
            }
            let Some(key) = self.string() else { break };
            self.skip_whitespace();
            if self.peek() != Some(b':') {
                break;
            }
            self.position += 1;
            let Some(value) = self.value(depth) else {
                break;
            };
            map.insert(key, value);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b'}') => {
                    self.position += 1;
                    closed = true;
                    break;
                }
                _ => break,
            }
        }
        (closed || !map.is_empty()).then_some(serde_json::Value::Object(map))
    }

    fn array(&mut self, depth: usize) -> Option<serde_json::Value> {
        let mut values = Vec::new();
        self.position += 1;
        let mut closed = false;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b']') => {
                    self.position += 1;
                    closed = true;
                    break;
                }
                None => break,
                _ => {}
            }
            let Some(value) = self.value(depth) else {
                break;
            };
            values.push(value);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b']') => {
                    self.position += 1;
                    closed = true;
                    break;
                }
                _ => break,
            }
        }
        (closed || !values.is_empty()).then_some(serde_json::Value::Array(values))
    }

    /// Returns `None` when the input ends inside a string started before it.
    fn string(&mut self) -> Option<String> {
        let start = self.position;
        self.position += 1;
        let bytes = self.input.as_bytes();
        while let Some(&byte) = bytes.get(self.position) {
            match byte {
                b'\\' => {
                    self.position += 1;
                    if self.position < bytes.len() {
                        self.position += 1;
                    }
                }
                b'"' => {
                    self.position += 1;
                    return serde_json::from_str::<String>(&self.input[start..self.position]).ok();
                }
                _ => self.position += 1,
            }
        }
        Some(decode_partial_string(&self.input[start..]))
    }

    fn number(&mut self) -> Option<serde_json::Value> {
        let start = self.position;
        while self
            .peek()
            .is_some_and(|byte| byte.is_ascii_digit() || b"-+.eE".contains(&byte))
        {
            self.position += 1;
        }
        let mut text = &self.input[start..self.position];
        while !text.is_empty() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                return value.is_number().then_some(value);
            }
            text = &text[..text.len() - 1];
        }
        None
    }
}

/// Decode the body of a JSON string that has not received its closing quote.
fn decode_partial_string(raw: &str) -> String {
    let raw = raw.strip_prefix('"').unwrap_or(raw);
    let mut text = raw.to_owned();
    loop {
        let quoted = format!("\"{text}\"");
        if let Ok(decoded) = serde_json::from_str::<String>(&quoted) {
            return decoded;
        }
        let trimmed = trim_incomplete_escape(&text);
        if trimmed.len() == text.len() {
            // Not an escape problem; show the raw text as it arrived.
            return text;
        }
        text.truncate(trimmed.len());
    }
}

fn trim_incomplete_escape(text: &str) -> &str {
    let bytes = text.as_bytes();
    let Some(backslash) = bytes.iter().rposition(|byte| *byte == b'\\') else {
        return text;
    };
    let tail = &bytes[backslash..];
    if tail.iter().all(|byte| *byte == b'\\') {
        // A trailing run of backslashes is dangling only when its count is odd.
        return if tail.len() % 2 == 1 {
            &text[..backslash + tail.len() - 1]
        } else {
            text
        };
    }
    if tail.get(1) == Some(&b'u') {
        let digits = tail[2..]
            .iter()
            .take_while(|byte| byte.is_ascii_hexdigit())
            .count();
        if tail.len() == 2 + digits && digits < 4 {
            return &text[..backslash];
        }
    }
    text
}

fn format_json_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::String(value) => unquoted(value),
        serde_json::Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(format_json_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        serde_json::Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!("{}: {}", unquoted(key), format_json_value(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn unquoted(value: &str) -> String {
    serde_json::to_string(value)
        .ok()
        .and_then(|quoted| {
            quoted
                .strip_prefix('"')
                .and_then(|quoted| quoted.strip_suffix('"'))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| value.to_owned())
}

fn timeout_ms(value: &serde_json::Value) -> Option<f64> {
    value["timeout_ms"]
        .as_f64()
        .filter(|ms| *ms > 0.0)
        .map(|ms| ms / 1_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &RenderedLine) -> String {
        line.line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn backgrounds_mark_each_tool_progress_state() {
        let theme = Theme::from(&crate::config::Config::default());
        let block = |is_error, progress| ToolBlock {
            name: "bash",
            arguments: r#"{"command":"pwd"}"#,
            result: "",
            images: &[],
            width: 80,
            is_error,
            progress,
            timing: Timing::new(0, 0),
        };
        assert_eq!(
            block(false, ToolProgress::Pending).background(&theme),
            Some(theme.tool_pending_bg)
        );
        assert_eq!(
            block(false, ToolProgress::Running).background(&theme),
            Some(theme.tool_running_bg)
        );
        assert_eq!(
            block(false, ToolProgress::Done).background(&theme),
            Some(theme.tool_bg)
        );
        assert_eq!(
            block(true, ToolProgress::Done).background(&theme),
            Some(theme.err_bg)
        );
    }

    #[test]
    fn image_only_result_is_not_pending_even_with_zero_elapsed_time() {
        let block = ToolBlock {
            name: "view_image",
            arguments: r#"{"path":"shot.png"}"#,
            result: "",
            images: &[crate::images::ImageBlock::new("image/png", "AA==")],
            width: 80,
            is_error: false,
            progress: ToolProgress::Done,
            timing: Timing::new(0, 0),
        };
        assert_eq!(block.counter(), None);
    }

    #[test]
    fn generic_arguments_omit_top_level_braces_and_string_quotes() {
        let theme = Theme::from(&crate::config::Config::default());
        let block = ToolBlock {
            name: "tool_search",
            arguments: r#"{"query":"alpha beta","limit":5,"options":{"tags":["one","two"]}}"#,
            result: "",
            images: &[],
            width: 80,
            is_error: false,
            progress: ToolProgress::Pending,
            timing: Timing::new(0, 0),
        };
        let lines = block.lines(&theme, false, 80);
        assert_eq!(
            text(&lines[0]),
            "tool_search query: alpha beta, limit: 5, options: {tags: [one, two]}"
        );
    }

    #[test]
    fn streaming_arguments_render_every_completed_field_and_arriving_string() {
        let theme = Theme::from(&crate::config::Config::default());
        let render = |name: &str, arguments: &str| {
            let block = ToolBlock {
                name,
                arguments,
                result: "",
                images: &[],
                width: 80,
                is_error: false,
                progress: ToolProgress::Streaming,
                timing: Timing::new(0, 0),
            };
            let lines = block.lines(&theme, false, 80);
            assert_eq!(
                text(&lines[0]),
                match name {
                    "bash" => format!("$ {}", bash_partial(arguments)),
                    _ => format!("{name} {}", generic_partial(arguments)),
                }
                .trim_end()
                .to_owned()
            );
            block.counter()
        };
        assert_eq!(
            render("bash", r#"{"command":"cargo te"#),
            Some("streaming".into())
        );
        assert_eq!(
            render("bash", r#"{"command":"echo \"hi"#),
            Some("streaming".into())
        );
        assert_eq!(
            render("tool_search", r#"{"query":"alpha b"#),
            Some("streaming".into())
        );
        assert_eq!(
            render(
                "tool_search",
                r#"{"query":"a","options":{"tags":["one","tw"#
            ),
            Some("streaming".into())
        );
        assert_eq!(
            render("tool_search", r#"{"query":"a","#),
            Some("streaming".into())
        );
        assert_eq!(
            render("tool_search", r#"{"query":"a","timeout": 12"#),
            Some("streaming".into())
        );
        assert_eq!(
            render("tool_search", r#"{"query":"#),
            Some("streaming".into())
        );
    }

    fn bash_partial(arguments: &str) -> String {
        let value = lenient_arguments(arguments).unwrap_or_default();
        value["command"]
            .as_str()
            .map(|command| command.replace('\n', " "))
            .unwrap_or_default()
    }

    fn generic_partial(arguments: &str) -> String {
        match lenient_arguments(arguments) {
            Some(serde_json::Value::Object(map)) => map
                .iter()
                .map(|(key, value)| format!("{}: {}", unquoted(key), format_json_value(value)))
                .collect::<Vec<_>>()
                .join(", "),
            _ => arguments.trim().to_owned(),
        }
    }

    #[test]
    fn streaming_arguments_render_as_a_pending_block() {
        let theme = Theme::from(&crate::config::Config::default());
        let block = ToolBlock {
            name: "bash",
            arguments: r#"{"command":"ec"#,
            result: "",
            images: &[],
            width: 80,
            is_error: false,
            progress: ToolProgress::Streaming,
            timing: Timing::new(0, 0),
        };
        assert_eq!(block.background(&theme), Some(theme.tool_pending_bg));
        assert_eq!(block.counter(), Some("streaming".to_owned()));
    }

    #[test]
    fn deeply_nested_arguments_stop_at_a_safe_depth_and_keep_earlier_fields() {
        for prefix in ["[", r#"{"child":"#] {
            let arguments = format!(r#"{{"query":"ok","deep":{}"#, prefix.repeat(10_000));
            assert_eq!(format_arguments(&arguments), "query: ok");
        }
    }

    #[test]
    fn partial_arguments_keep_nested_and_escaped_values() {
        assert_eq!(
            lenient_arguments(r#"{"command":"a\"b"#),
            Some(serde_json::json!({ "command": "a\"b" }))
        );
        assert_eq!(
            lenient_arguments(r#"{"options":{"tags":["one","tw"#),
            Some(serde_json::json!({ "options": { "tags": ["one", "tw"] } }))
        );
        assert_eq!(
            lenient_arguments(r#"{"command":"line\n"#),
            Some(serde_json::json!({ "command": "line\n" }))
        );
        assert_eq!(
            lenient_arguments(r#"{"command":""#),
            Some(serde_json::json!({ "command": "" }))
        );
        assert_eq!(lenient_arguments(""), None);
        assert_eq!(lenient_arguments("  not json  "), None);
    }

    #[test]
    fn invalid_generic_arguments_render_unchanged() {
        let theme = Theme::from(&crate::config::Config::default());
        let block = ToolBlock {
            name: "plain",
            arguments: "  not json  ",
            result: "",
            images: &[],
            width: 80,
            is_error: false,
            progress: ToolProgress::Pending,
            timing: Timing::new(0, 0),
        };
        let lines = block.lines(&theme, false, 80);
        assert_eq!(text(&lines[0]), "plain not json");
    }
}
