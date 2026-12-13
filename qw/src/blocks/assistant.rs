use ratatui::text::Line;

use super::ChatBlock;
use crate::theme::Theme;

pub(super) struct AssistantBlock<'a> {
    pub text: &'a str,
}

impl ChatBlock for AssistantBlock<'_> {
    fn is_model(&self) -> bool {
        true
    }

    fn lines(&self, theme: &Theme, _show_tool_content: bool) -> Vec<Line<'static>> {
        crate::highlight::markdown_lines(self.text, theme)
    }
}
