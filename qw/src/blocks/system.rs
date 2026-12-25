use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{ChatBlock, styled_heading, timed_counter};
use crate::chat::Timing;
use crate::highlight::RenderedLine;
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

    fn lines(&self, theme: &Theme, show_tool_content: bool, width: usize) -> Vec<RenderedLine> {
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
        let mut lines = vec![RenderedLine::from(heading)];
        if !self.body.is_empty() && (!collapsible || show_tool_content) {
            if self.name == "aside" {
                lines.extend(crate::highlight::markdown_rendered(self.body, theme, width));
            } else {
                lines.extend(self.body.split('\n').map(|text| {
                    RenderedLine::from(Line::from(Span::styled(
                        text.to_owned(),
                        Style::default().fg(theme.fg_light),
                    )))
                }));
            }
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

#[cfg(test)]
mod tests {
    use ratatui::style::Modifier;

    use super::*;

    fn text(line: &RenderedLine) -> String {
        line.line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn aside_bodies_render_markdown() {
        let theme = Theme::from(&crate::config::Config::default());
        let block = SystemBlock {
            name: "aside",
            params: "test/model",
            body: "**bold** answer\n\n- one\n- two",
            timing: Timing::new(0, 0),
        };
        let lines = block.lines(&theme, false, 80);
        let bold = lines
            .iter()
            .find(|line| text(line) == "bold answer")
            .unwrap();
        assert!(bold.line.spans.iter().any(|span| {
            span.content == "bold" && span.style.add_modifier.contains(Modifier::BOLD)
        }));
        assert!(lines.iter().any(|line| text(line) == "- one"));
        assert!(lines.iter().any(|line| text(line) == "- two"));
    }
}
