use ratatui::style::Color;
use ratatui::text::Line;

use super::ChatBlock;
use crate::highlight::RenderedLine;
use crate::theme::Theme;

pub(super) struct UserBlock<'a> {
    pub text: &'a str,
    pub images: &'a [crate::images::ImageBlock],
}

impl ChatBlock for UserBlock<'_> {
    fn background(&self, theme: &Theme) -> Option<Color> {
        Some(theme.user_bg)
    }

    fn lines(&self, theme: &Theme, _show_tool_content: bool, width: usize) -> Vec<RenderedLine> {
        let mut lines = crate::highlight::user_markdown_rendered(self.text, theme, width);
        for (index, image) in self.images.iter().enumerate() {
            lines.push(
                Line::from(ratatui::text::Span::styled(
                    format!(
                        "[image {}: {} · {}KB]",
                        index + 1,
                        image.mime_type,
                        image.expected_bytes().div_ceil(1024)
                    ),
                    ratatui::style::Style::default().fg(theme.fg_light),
                ))
                .into(),
            );
        }
        lines
    }

    fn default_insets(&self) -> (u16, u16) {
        (2, 2)
    }

    fn user_first_line(&self) -> Option<String> {
        self.text.split('\n').next().map(str::to_owned)
    }
}
