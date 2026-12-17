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
        if self.name == "bash" {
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
        if show_tool_content && !self.result.is_empty() {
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
        if self.timing.current.is_zero()
            && self.timing.total.is_zero()
            && !self.is_error
            && self.result.is_empty()
        {
            return Some("pending".to_owned());
        }
        Some(format_tool_timing(self.timing, self.arguments))
    }

    fn single_line(&self, index: usize, show_tool_content: bool) -> bool {
        index == 0 && !show_tool_content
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

fn format_tool_timing(timing: Timing, arguments: &str) -> String {
    let elapsed = format_duration(timing.current);
    match serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|value| value["timeout"].as_f64())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
    {
        Some(timeout) => format!("{elapsed}/{timeout}s"),
        None => elapsed,
    }
}
