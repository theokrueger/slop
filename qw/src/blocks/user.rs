use ratatui::style::Color;
use ratatui::text::Line;

use super::ChatBlock;
use crate::theme::Theme;

pub(super) struct UserBlock<'a> {
    pub text: &'a str,
}

impl ChatBlock for UserBlock<'_> {
    fn background(&self, theme: &Theme) -> Option<Color> {
        Some(theme.user_bg)
    }

    fn lines(&self, theme: &Theme, _show_tool_content: bool) -> Vec<Line<'static>> {
        crate::highlight::user_markdown_lines(self.text, theme)
    }

    fn default_insets(&self) -> (u16, u16) {
        (2, 2)
    }

    fn user_first_line(&self) -> Option<String> {
        self.text.split('\n').next().map(str::to_owned)
    }
}
