//! Temporary harness/provider values. Replace these functions with real
//! streaming, accounting, and tool execution when the backend is implemented.

use crate::chat::ChatItem;

#[derive(Debug, Clone)]
pub struct Status {
    pub tokens_per_second: f64,
    pub directory: String,
    pub context_used: u64,
    pub context_limit: u64,
    pub cost_usd: f64,
    pub model: String,
    pub thinking_level: String,
}

impl Status {
    pub fn cycle_thinking_level(&mut self) {
        const LEVELS: [&str; 4] = ["off", "low", "medium", "high"];
        let current = LEVELS
            .iter()
            .position(|level| *level == self.thinking_level)
            .unwrap_or(LEVELS.len() - 1);
        self.thinking_level = LEVELS[(current + 1) % LEVELS.len()].to_owned();
    }

    pub fn context_percent(&self) -> u64 {
        if self.context_limit == 0 {
            return 0;
        }
        (self.context_used.saturating_mul(100) / self.context_limit).min(100)
    }

    pub fn formatted_context_limit(&self) -> String {
        format_context_size(self.context_limit)
    }
}

fn format_context_size(value: u64) -> String {
    let value = round_significant(value, 2);
    let (divisor, suffix) = if value >= 1_000_000 {
        (1_000_000.0, "M")
    } else if value >= 1_000 {
        (1_000.0, "k")
    } else {
        return value.to_string();
    };

    let scaled = value as f64 / divisor;
    let formatted = if scaled < 10.0 {
        format!("{scaled:.1}")
    } else {
        format!("{scaled:.0}")
    };
    format!("{}{suffix}", formatted.trim_end_matches(".0"))
}

fn round_significant(value: u64, significant_digits: u32) -> u64 {
    if value == 0 {
        return 0;
    }
    let digits = value.ilog10() + 1;
    if digits <= significant_digits {
        return value;
    }

    let factor = 10_u128.pow(digits - significant_digits);
    let rounded = (u128::from(value) + factor / 2) / factor * factor;
    rounded.min(u128::from(u64::MAX)) as u64
}

pub fn dummy_status(directory: String) -> Status {
    Status {
        tokens_per_second: 42.8,
        directory,
        context_used: 54_000,
        context_limit: 128_000,
        cost_usd: 0.137,
        model: "claude-sonnet-4.5".to_owned(),
        thinking_level: "high".to_owned(),
    }
}

pub fn dummy_conversation() -> Vec<ChatItem> {
    vec![
        ChatItem::System("Harness not connected; displaying dummy conversation data.".into()),
        ChatItem::User("Inspect the project and explain how the interface is organized.".into()),
        ChatItem::Thinking(
            "I’ll look at the entry point first, then trace the UI and configuration modules."
                .into(),
        ),
        ChatItem::ToolCall {
            name: "read".into(),
            arguments: "src/main.rs".into(),
            result: "Read 42 lines · the terminal session starts the event loop.".into(),
        },
        ChatItem::Assistant(
            "The interface is split into chat, a one-line status area, and an expandable prompt. Configuration is loaded before the terminal enters raw mode."
                .into(),
        ),
        ChatItem::ToolCall {
            name: "bash".into(),
            arguments: "cargo test".into(),
            result: "✓ all tests passed".into(),
        },
        ChatItem::Assistant(
            "This conversation is dummy data. Model streaming and real tools will be connected later."
                .into(),
        ),
        ChatItem::Error("Example error message for testing the error background.".into()),
    ]
}

/// Cancellation stub for the future asynchronous model runner.
pub fn cancel() {}

pub fn dummy_response(_prompt: &str) -> ChatItem {
    ChatItem::Assistant(
        "Prompt received. This is a dummy response; no coding harness is connected yet.".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_size_is_capped_at_two_significant_figures() {
        assert_eq!(format_context_size(128_000), "130k");
        assert_eq!(format_context_size(1_280_000), "1.3M");
        assert_eq!(format_context_size(54_000), "54k");
        assert_eq!(format_context_size(999), "1k");
        assert_eq!(format_context_size(42), "42");
    }
}
