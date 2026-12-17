//! Renderable chat blocks. Every chat item except the editor prompt has its
//! own block implementation behind a shared trait.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::text::Span;

use crate::chat::ChatItem;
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

    fn lines(&self, theme: &Theme, show_tool_content: bool) -> Vec<Line<'static>>;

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
    fn lines(&self, _theme: &Theme, _show_tool_content: bool) -> Vec<Line<'static>> {
        Vec::new()
    }
}

pub(crate) fn block(item: &ChatItem) -> Box<dyn ChatBlock + '_> {
    match item {
        ChatItem::User(text) => Box::new(user::UserBlock { text, images: &[] }),
        ChatItem::UserWithImages { text, images } => Box::new(user::UserBlock { text, images }),
        ChatItem::Context(_) => Box::new(HiddenBlock),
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
        ChatItem::ToolCall {
            name,
            arguments,
            result,
            images,
            is_error,
            timing,
            ..
        } => Box::new(tool::ToolBlock {
            name,
            arguments,
            result,
            images,
            is_error: *is_error,
            timing: *timing,
        }),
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
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{:.1}s", duration.as_secs_f64().max(0.1))
    } else if seconds < 3_600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3_600, seconds % 3_600 / 60)
    }
}
