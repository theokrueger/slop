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
    pub timing: Timing,
}

impl ChatBlock for ToolBlock<'_> {
    fn background(&self, theme: &Theme) -> Option<Color> {
        Some(if self.is_error {
            theme.err_bg
        } else {
            theme.tool_bg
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
                let background = if self.is_error {
                    theme.err_bg
                } else {
                    theme.tool_bg
                };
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
        let args = serde_json::from_str::<serde_json::Value>(self.arguments).unwrap_or_default();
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
    let value = serde_json::from_str::<serde_json::Value>(arguments).unwrap_or_default();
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
    serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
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
    let value = serde_json::from_str::<serde_json::Value>(arguments).ok();
    let command = value
        .as_ref()
        .and_then(|value| value["command"].as_str().map(str::to_owned))
        .unwrap_or_else(|| arguments.to_owned());
    command.replace("\r\n", "\n").replace('\r', "\n")
}

fn format_arguments(arguments: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(serde_json::Value::Object(map)) => map
            .iter()
            .map(|(key, value)| format!("{}: {}", unquoted(key), format_json_value(value)))
            .collect::<Vec<_>>()
            .join(", "),
        Ok(value) => format_json_value(&value),
        Err(_) => arguments.trim().to_owned(),
    }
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
    fn image_only_result_is_not_pending_even_with_zero_elapsed_time() {
        let block = ToolBlock {
            name: "view_image",
            arguments: r#"{"path":"shot.png"}"#,
            result: "",
            images: &[crate::images::ImageBlock::new("image/png", "AA==")],
            width: 80,
            is_error: false,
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
            timing: Timing::new(0, 0),
        };
        let lines = block.lines(&theme, false, 80);
        assert_eq!(
            text(&lines[0]),
            "tool_search query: alpha beta, limit: 5, options: {tags: [one, two]}"
        );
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
            timing: Timing::new(0, 0),
        };
        let lines = block.lines(&theme, false, 80);
        assert_eq!(text(&lines[0]), "plain not json");
    }
}
