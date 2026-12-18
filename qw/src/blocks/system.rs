use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{ChatBlock, styled_heading, timed_counter};
use crate::chat::Timing;
use crate::theme::Theme;

pub(super) struct SystemBlock<'a> {
    pub name: &'a str,
    pub params: &'a str,
    pub body: &'a str,
    pub timing: Timing,
}

impl ChatBlock for SystemBlock<'_> {
    fn background(&self, theme: &Theme) -> Option<Color> {
        Some(theme.sys_bg)
    }

    fn lines(&self, theme: &Theme, show_tool_content: bool) -> Vec<Line<'static>> {
        let agent_notice = self.name == "agent";
        let process_notice = self.name == "&";
        let collapsible = agent_notice || process_notice;
        let heading = if agent_notice {
            styled_heading(">", self.params, theme)
        } else if process_notice {
            styled_heading("&", self.params, theme)
        } else {
            styled_heading(self.name, self.params, theme)
        };
        let mut lines = vec![heading];
        if !self.body.is_empty() && (!collapsible || show_tool_content) {
            lines.extend(self.body.split('\n').map(|text| {
                Line::from(Span::styled(
                    text.to_owned(),
                    Style::default().fg(theme.fg_light),
                ))
            }));
        }
        lines
    }

    fn counter(&self) -> Option<String> {
        timed_counter(self.timing)
    }

    fn single_line(&self, index: usize, show_tool_content: bool) -> bool {
        let collapsible = self.name == "agent" || self.name == "&";
        index == 0 && (!collapsible || !show_tool_content)
    }
}
