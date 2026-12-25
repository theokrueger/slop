use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::{ChatBlock, styled_heading, timed_counter};
use crate::chat::Timing;
use crate::highlight::RenderedLine;
use crate::theme::Theme;

pub(super) struct ErrorBlock<'a> {
    pub source: &'a str,
    pub body: &'a str,
    pub timing: Timing,
}

impl ChatBlock for ErrorBlock<'_> {
    fn background(&self, theme: &Theme) -> Option<Color> {
        Some(theme.err_bg)
    }

    fn lines(&self, theme: &Theme, _show_tool_content: bool, _width: usize) -> Vec<RenderedLine> {
        let mut lines = vec![RenderedLine::from(styled_heading(
            "error",
            self.source,
            theme,
        ))];
        lines.extend(self.body.split('\n').map(|text| {
            RenderedLine::from(Line::from(Span::styled(
                text.to_owned(),
                Style::default().fg(theme.fg_light),
            )))
        }));
        lines
    }

    fn counter(&self) -> Option<String> {
        timed_counter(self.timing)
    }

    fn single_line(&self, index: usize, _show_tool_content: bool) -> bool {
        index == 0
    }
}
