//! Renderable chat blocks. Every chat item except the editor prompt has its
//! own block implementation behind a shared trait.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::text::Span;

use crate::chat::{ChatItem, Timing};
use crate::highlight::RenderedLine;
use crate::theme::Theme;

mod assistant;
mod error;
mod system;
mod thinking;
mod tool;
mod user;

pub(crate) trait ChatBlock {
    fn is_model(&self) -> bool {
        false
    }

    fn background(&self, _theme: &Theme) -> Option<Color> {
        None
    }

    /// Renders the block into chat lines. `width` is the cell width available
    /// to each line's content, which wide constructs such as tables fit into.
    fn lines(&self, theme: &Theme, show_tool_content: bool, width: usize) -> Vec<RenderedLine>;

    fn default_insets(&self) -> (u16, u16) {
        (0, 0)
    }

    fn counter(&self) -> Option<String> {
        None
    }

    fn single_line(&self, index: usize, _show_tool_content: bool) -> bool {
        let _ = index;
        false
    }

    fn user_first_line(&self) -> Option<String> {
        None
    }
}

struct HiddenBlock;

impl ChatBlock for HiddenBlock {
    fn lines(&self, _theme: &Theme, _show_tool_content: bool, _width: usize) -> Vec<RenderedLine> {
        Vec::new()
    }
}

#[allow(dead_code)]
pub(crate) fn block(item: &ChatItem) -> Box<dyn ChatBlock + '_> {
    block_with_width(item, 80)
}

pub(crate) fn block_with_width(item: &ChatItem, width: u16) -> Box<dyn ChatBlock + '_> {
    match item {
        ChatItem::User(text) => Box::new(user::UserBlock { text, images: &[] }),
        ChatItem::UserWithImages { text, images } => Box::new(user::UserBlock { text, images }),
        ChatItem::Context(_) | ChatItem::Command(_) => Box::new(HiddenBlock),
        ChatItem::Assistant(text) => Box::new(assistant::AssistantBlock { text }),
        ChatItem::Thinking(thinking) => Box::new(thinking::ThinkingBlock {
            text: &thinking.text,
        }),
        ChatItem::System {
            name,
            params,
            body,
            timing,
        } => Box::new(system::SystemBlock {
            name,
            params,
            body,
            timing: *timing,
        }),
        ChatItem::Error {
            source,
            body,
            timing,
        } => Box::new(error::ErrorBlock {
            source,
            body,
            timing: *timing,
        }),
        ChatItem::ToolCallStream {
            name, arguments, ..
        } => Box::new(tool::ToolBlock {
            name,
            arguments,
            result: "",
            images: &[],
            width,
            is_error: false,
            progress: tool::ToolProgress::Streaming,
            timing: Timing::new(0, 0),
        }),
        ChatItem::ToolCall {
            name,
            arguments,
            result,
            images,
            is_error,
            timing,
            ..
        } => {
            let progress = if *is_error || !timing.total.is_zero() || item.is_tool_notice() {
                tool::ToolProgress::Done
            } else if timing.current.is_zero() {
                tool::ToolProgress::Pending
            } else {
                tool::ToolProgress::Running
            };
            Box::new(tool::ToolBlock {
                name,
                arguments,
                result,
                images,
                width,
                is_error: *is_error,
                progress,
                timing: *timing,
            })
        }
    }
}

pub(crate) fn styled_heading(label: &str, details: &str, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(
        label.to_owned(),
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
    )];
    let details = details.trim();
    if !details.is_empty() {
        spans.push(Span::styled(
            format!(" {details}"),
            Style::default().fg(theme.fg),
        ));
    }
    Line::from(spans)
}

pub(crate) fn format_timing(timing: crate::chat::Timing) -> String {
    format!(
        "{}/{}",
        format_duration(timing.current),
        format_duration(timing.total)
    )
}

pub(crate) fn timed_counter(timing: crate::chat::Timing) -> Option<String> {
    (timing.current > std::time::Duration::ZERO || timing.total > std::time::Duration::ZERO).then(
        || {
            // Without a distinct timeout/budget, only show the elapsed time.
            if timing.total == timing.current {
                format_duration(timing.current)
            } else {
                format_timing(timing)
            }
        },
    )
}

pub(crate) fn format_duration(duration: std::time::Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64().max(0.1))
}
