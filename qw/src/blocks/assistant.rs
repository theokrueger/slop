use super::ChatBlock;
use crate::highlight::RenderedLine;
use crate::theme::Theme;

pub(super) struct AssistantBlock<'a> {
    pub text: &'a str,
}

impl ChatBlock for AssistantBlock<'_> {
    fn is_model(&self) -> bool {
        true
    }

    fn lines(&self, theme: &Theme, _show_tool_content: bool, width: usize) -> Vec<RenderedLine> {
        crate::highlight::markdown_rendered(self.text, theme, width)
    }
}
