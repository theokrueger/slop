use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::ChatBlock;
use crate::highlight::RenderedLine;
use crate::theme::Theme;

pub(super) struct ThinkingBlock<'a> {
    pub text: &'a str,
}

impl ChatBlock for ThinkingBlock<'_> {
    fn is_model(&self) -> bool {
        true
    }

    fn lines(&self, theme: &Theme, _show_tool_content: bool, _width: usize) -> Vec<RenderedLine> {
        self.text
            .split('\n')
            .map(|text| {
                RenderedLine::from(Line::from(Span::styled(
                    text.to_owned(),
                    Style::default()
                        .fg(theme.fg_light)
                        .add_modifier(Modifier::ITALIC),
                )))
            })
            .collect()
    }
}
