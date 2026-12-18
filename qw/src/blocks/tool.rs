use std::time::Duration;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{ChatBlock, format_duration, styled_heading};
use crate::chat::Timing;
use crate::theme::Theme;

const MAX_TOOL_OUTPUT_LINES: usize = 15;

pub(super) struct ToolBlock<'a> {
    pub name: &'a str,
    pub arguments: &'a str,
    pub result: &'a str,
    pub images: &'a [crate::images::ImageBlock],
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

    fn lines(&self, theme: &Theme, show_tool_content: bool) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if self.name == "agent" || self.name == "bash_background" {
            let (title, display) = if self.name == "agent" {
                (">", agent_display(self.arguments))
            } else {
                ("&", background_display(self.arguments))
            };
            let details = match (&display.action, &display.target) {
                (Some(action), Some(target)) if !target.is_empty() => {
                    format!("{action} {target}")
                }
                (Some(action), _) => action.clone(),
                (None, _) => self.arguments.trim().to_owned(),
            };
            lines.push(styled_heading(title, &details, theme));
            if show_tool_content && let Some(message) = display.message {
                for line in message.trim_end_matches(['\n', '\r']).lines() {
                    lines.push(Line::from(Span::styled(
                        line.trim_end_matches('\r').to_owned(),
                        Style::default().fg(theme.fg_light),
                    )));
                }
            }
        } else if self.name == "bash" {
            let command = bash_command(self.arguments);
            if show_tool_content {
                let mut command_lines = command.lines();
                lines.push(styled_heading(
                    "$",
                    command_lines.next().unwrap_or_default(),
                    theme,
                ));
                for continuation in command_lines {
                    lines.push(Line::from(Span::styled(
                        format!("  {}", continuation.trim_end()),
                        Style::default().fg(theme.fg),
                    )));
                }
            } else {
                lines.push(styled_heading(
                    "$",
                    &command.replace(['\n', '\r', '\t'], " "),
                    theme,
                ));
            }
        } else {
            lines.push(styled_heading(self.name, self.arguments, theme));
        }
        for (index, image) in self.images.iter().enumerate() {
            lines.push(Line::from(Span::styled(
                format!(
                    "[image {}: {} · {}KB]",
                    index + 1,
                    image.mime_type,
                    image.expected_bytes().div_ceil(1024)
                ),
                Style::default().fg(theme.fg_light),
            )));
        }
        let succeeds_hidden = match self.name {
            "agent" => agent_display(self.arguments).action.as_deref() != Some("list"),
            "bash_background" => {
                background_display(self.arguments).action.as_deref() != Some("list")
            }
            _ => false,
        };
        let show_result =
            show_tool_content && !self.result.is_empty() && !(succeeds_hidden && !self.is_error);
        if show_result {
            let output = self.result.trim_end_matches(['\n', '\r']);
            let output_lines = output.split('\n').collect::<Vec<_>>();
            let omitted = output_lines.len().saturating_sub(MAX_TOOL_OUTPUT_LINES);
            if omitted > 0 {
                lines.push(Line::from(Span::styled(
                    format!("... ({omitted} earlier lines)"),
                    Style::default().fg(theme.fg_light),
                )));
            }
            lines.extend(output_lines[omitted..].iter().map(|text| {
                Line::from(Span::styled(
                    text.trim_end_matches('\r').to_owned(),
                    Style::default().fg(theme.fg_light),
                ))
            }));
        }
        lines
    }

    fn counter(&self) -> Option<String> {
        if self.name == "agent" && agent_display(self.arguments).action.as_deref() != Some("wait") {
            return None;
        }
        if self.name == "bash_background"
            && background_display(self.arguments).action.as_deref() != Some("await")
        {
            return None;
        }
        if self.timing.current.is_zero()
            && self.timing.total.is_zero()
            && !self.is_error
            && self.result.is_empty()
        {
            return Some("pending".to_owned());
        }
        if tool_budget_seconds(self.arguments).is_none()
            && self.timing.current < Duration::from_millis(250)
        {
            return None;
        }
        Some(format_tool_timing(self.timing, self.arguments))
    }

    fn single_line(&self, index: usize, show_tool_content: bool) -> bool {
        index == 0 && !show_tool_content
    }
}

struct AgentDisplay {
    action: Option<String>,
    target: Option<String>,
    message: Option<String>,
}

fn agent_display(arguments: &str) -> AgentDisplay {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return AgentDisplay {
            action: None,
            target: None,
            message: None,
        };
    };
    let Some(value) = value.as_object() else {
        return AgentDisplay {
            action: None,
            target: None,
            message: None,
        };
    };
    let action = value
        .get("action")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let target = match action.as_deref() {
        Some("spawn") => value.get("task_name"),
        Some("message") | Some("stop") => value.get("target"),
        Some("list") => value.get("path_prefix"),
        _ => None,
    }
    .and_then(serde_json::Value::as_str)
    .map(str::to_owned);
    let message = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_owned);
    AgentDisplay {
        action,
        target,
        message,
    }
}

fn background_display(arguments: &str) -> AgentDisplay {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return AgentDisplay {
            action: None,
            target: None,
            message: None,
        };
    };
    let Some(value) = value.as_object() else {
        return AgentDisplay {
            action: None,
            target: None,
            message: None,
        };
    };
    let action = value
        .get("action")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let target = match action.as_deref() {
        Some("run") => value.get("handle"),
        Some("list") => value.get("handle_prefix"),
        Some("await") | Some("stop") | Some("output") => value.get("handle"),
        _ => None,
    }
    .and_then(serde_json::Value::as_str)
    .map(str::to_owned);
    let message = value
        .get("command")
        .and_then(serde_json::Value::as_str)
        .filter(|command| !command.is_empty())
        .map(str::to_owned);
    AgentDisplay {
        action,
        target,
        message,
    }
}

fn bash_command(arguments: &str) -> String {
    let value = serde_json::from_str::<serde_json::Value>(arguments).ok();
    let command = value
        .as_ref()
        .and_then(|value| value["command"].as_str().map(str::to_owned))
        .unwrap_or_else(|| arguments.to_owned());
    command.replace("\r\n", "\n").replace('\r', "\n")
}

fn tool_budget_seconds(arguments: &str) -> Option<f64> {
    let value = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    value["timeout"]
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .or_else(|| {
            value["timeout_ms"]
                .as_f64()
                .filter(|milliseconds| milliseconds.is_finite() && *milliseconds > 0.0)
                .map(|milliseconds| milliseconds / 1_000.0)
        })
}

fn format_tool_timing(timing: Timing, arguments: &str) -> String {
    let elapsed = format_duration(timing.current);
    match tool_budget_seconds(arguments) {
        Some(timeout) => format!("{elapsed}/{timeout}s"),
        None => elapsed,
    }
}
